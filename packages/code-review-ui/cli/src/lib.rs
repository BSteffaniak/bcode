#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Command handling for `bcode-review`, independent of the daemon implementation.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use bcode_code_review_ui::ReviewBcode;
use bcode_code_review_ui::cli::ReviewCommand;
use clap::Parser;

/// Interactive terminal code review.
#[derive(Debug, Parser)]
#[command(name = "bcode-review", version, about)]
struct Args {
    /// Run as if started in this directory.
    #[arg(short = 'C', long = "path", value_name = "DIR")]
    path: Option<PathBuf>,
    /// Print which configuration files are read for the current directory, in order, and exit,
    /// ignoring any subcommand.
    #[arg(long)]
    print_config_paths: bool,
    /// Start with every review's agents in permission bypass: their tools run without asking.
    #[arg(long = "dangerously-bypass-all-permissions", visible_alias = "yolo")]
    dangerously_bypass_all_permissions: bool,
    /// Use this installed Bcode executable and its daemon instead of the Bcode built into
    /// bcode-review. Takes precedence over `BCODE_BIN`.
    #[arg(long, value_name = "PATH")]
    bcode: Option<PathBuf>,
    /// What to open or do; the review home when absent.
    #[command(subcommand)]
    command: Option<ReviewCommand>,
}

/// The Bcode the review uses: `--bcode`, else `BCODE_BIN`, each naming an installed Bcode;
/// otherwise the one built into bcode-review.
fn chosen_bcode(option: Option<PathBuf>, bcode_bin: Option<OsString>) -> ReviewBcode {
    option
        .or_else(|| {
            bcode_bin
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        })
        .map_or(ReviewBcode::Embedded { open_with: None }, |executable| {
            ReviewBcode::Installed {
                executable: Some(executable),
            }
        })
}

/// Run the review command, asking the executable to register its daemon only
/// when the user has not selected an installed Bcode.
///
/// The arguments are the process's own, and `-C` changes its working directory. For `--help`,
/// `--version` or a usage error, the process exits here instead of returning.
///
/// # Panics
///
/// Panics if printing to standard output or standard error fails, or if the app or `publish` runs
/// outside a Tokio runtime.
pub async fn run(embed_bcode: impl FnOnce() -> Result<(), String>) -> ExitCode {
    let args = Args::parse();
    if let Some(path) = &args.path
        && let Err(error) = std::env::set_current_dir(path)
    {
        eprintln!("bcode-review: {}: {error}", path.display());
        return ExitCode::FAILURE;
    }
    if args.print_config_paths {
        let start = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let config = bcode_code_review_ui::config::load(&start);
        for file in &config.files {
            println!("{}", file.display());
        }
        for diagnostic in &config.diagnostics {
            eprintln!("bcode-review: {diagnostic}");
        }
        return ExitCode::SUCCESS;
    }
    let launch =
        bcode_code_review_ui::ReviewLaunch::with_bypass(args.dangerously_bypass_all_permissions);
    let bcode = chosen_bcode(
        args.bcode,
        std::env::var_os(bcode_daemon_lifecycle::BCODE_BIN_ENV),
    );
    if matches!(bcode, ReviewBcode::Embedded { .. })
        && let Err(error) = embed_bcode()
    {
        eprintln!("bcode-review: {error}");
        return ExitCode::FAILURE;
    }
    match Box::pin(bcode_code_review_ui::cli::run_with(
        args.command,
        bcode,
        launch,
    ))
    .await
    {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("bcode-review: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_option_wins_over_bcode_bin_and_both_name_an_installed_bcode() {
        let installed = |path: &str| ReviewBcode::Installed {
            executable: Some(PathBuf::from(path)),
        };
        assert_eq!(
            chosen_bcode(Some("/opt/a/bcode".into()), Some("/opt/b/bcode".into())),
            installed("/opt/a/bcode")
        );
        assert_eq!(
            chosen_bcode(None, Some("/opt/b/bcode".into())),
            installed("/opt/b/bcode")
        );
    }

    #[test]
    fn without_a_choice_the_review_embeds_bcode() {
        assert_eq!(
            chosen_bcode(None, None),
            ReviewBcode::Embedded { open_with: None }
        );
        // An empty BCODE_BIN chooses nothing, as for Bcode's own lookup.
        assert_eq!(
            chosen_bcode(None, Some(OsString::new())),
            ReviewBcode::Embedded { open_with: None }
        );
    }

    #[test]
    fn bcode_names_an_executable() {
        let args = Args::try_parse_from(["bcode-review", "--bcode", "/opt/bcode"])
            .expect("--bcode parses");
        assert_eq!(args.bcode, Some(PathBuf::from("/opt/bcode")));
    }

    #[test]
    fn yolo_starts_the_review_with_its_agents_in_permission_bypass() {
        let args = Args::try_parse_from(["bcode-review", "--yolo"]).expect("--yolo parses");
        assert!(args.dangerously_bypass_all_permissions);
        let args = Args::try_parse_from(["bcode-review", "--dangerously-bypass-all-permissions"])
            .expect("the long form parses");
        assert!(args.dangerously_bypass_all_permissions);
        assert!(
            !Args::try_parse_from(["bcode-review"])
                .unwrap()
                .dangerously_bypass_all_permissions
        );
    }
}
