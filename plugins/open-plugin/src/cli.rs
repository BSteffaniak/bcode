//! Statically bundled `bcode open` CLI contribution.

use std::io::{self, IsTerminal as _};
use std::sync::Arc;

use bcode_page::resources::{Fetcher, ResourceIssue, SourceRules};
use bcode_plugin_sdk::{StaticCliFuture, StaticCliOutcome, StaticCliRegistration};
use clap::{CommandFactory, FromArgMatches, Parser, ValueEnum};

use crate::load::Target;
use crate::render::EngineSettings;

#[derive(Debug, Parser)]
#[command(
    name = "open",
    about = "Render an HTML file or web page for the terminal",
    long_about = "Render an HTML file or web page for the terminal.\n\nPrints the page laid out at the terminal width, or opens a full-screen viewer with -i where scripts run, controls take input and links navigate."
)]
struct OpenCli {
    /// HTML file, http(s) URL, or `-` for stdin.
    target: Option<String>,
    /// Open a full-screen viewer.
    #[arg(short, long)]
    interactive: bool,
    /// When to use page colors and text styles.
    #[arg(long, value_enum)]
    color: Option<ColorMode>,
    /// Print layout width in cells (default: terminal width, else 80); ignored with -i.
    #[arg(long)]
    width: Option<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ColorMode {
    Always,
    Auto,
    Never,
}

pub(crate) fn registration() -> StaticCliRegistration {
    StaticCliRegistration {
        requires_daemon: |_| false,
        command: OpenCli::command,
        invoke,
        invoke_with_execution: None,
    }
}

fn invoke(matches: clap::ArgMatches) -> StaticCliFuture {
    Box::pin(async move {
        let cli = OpenCli::from_arg_matches(&matches).map_err(|error| error.to_string())?;
        // Loading and laying pages out block; keep them off the async runtime's threads.
        tokio::task::spawn_blocking(move || run(cli))
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        Ok(StaticCliOutcome::default())
    })
}

/// `[page]` configuration as `bcode open` uses it; configuration only refines behavior, so an
/// unreadable configuration falls back to defaults.
struct OpenConfig {
    settings: EngineSettings,
    rules: SourceRules,
}

/// The settings of `config`. Without them nothing is opened: they may turn scripts off and
/// deny sources.
fn open_config(
    config: Result<bcode_config::BcodeConfig, bcode_config::ConfigError>,
) -> io::Result<OpenConfig> {
    let config = config.map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("nothing was opened, because the configuration cannot be read: {error}"),
        )
    })?;
    Ok(OpenConfig {
        settings: EngineSettings::of(&config.page),
        rules: SourceRules {
            allow: config.page.sources.allow,
            ask: config.page.sources.ask,
            deny: config.page.sources.deny,
        },
    })
}

fn resolve_target(argument: Option<String>, stdin_is_terminal: bool) -> io::Result<Target> {
    match argument {
        Some(argument) => Ok(Target::parse(&argument)),
        None if stdin_is_terminal => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "`bcode open` requires a file path, a URL or piped stdin",
        )),
        None => Ok(Target::Stdin),
    }
}

fn run(cli: OpenCli) -> io::Result<()> {
    let target = resolve_target(cli.target, io::stdin().is_terminal())?;
    let config = open_config(bcode_config::load_config())?;
    let fetcher: Arc<dyn Fetcher + Send + Sync> = Arc::new(bcode_page::fetch::HttpFetcher::new());
    let stdout_is_terminal = io::stdout().is_terminal();
    let styled = effective_color(cli.color, std::env::var_os("NO_COLOR").is_some())
        .uses_styles(stdout_is_terminal, cli.interactive);
    if cli.interactive {
        return crate::viewer::run(&target, config.settings, config.rules, fetcher, styled);
    }
    let document = crate::load::fetch_document(&target, fetcher.as_ref())?;
    let plan = crate::load::plan(&document, &config.rules);
    let loaded = crate::load::finish(
        document,
        plan,
        false,
        &config.rules,
        fetcher.as_ref(),
        config.settings.fetch,
    );
    report_issues(&mut io::stderr().lock(), &loaded.issues);
    let width = cli.width.unwrap_or_else(|| {
        if stdout_is_terminal {
            bmux_terminal::terminal::size().map_or(80, |(width, _)| width.max(1))
        } else {
            80
        }
    });
    let lines = match crate::render::builtin_engine() {
        Some(engine) => {
            let document = crate::render::load_document(
                &engine,
                &loaded,
                &config.settings,
                &config.rules,
                fetcher,
            )
            .map_err(io::Error::other)?;
            crate::render::print_lines(&document, width, styled)
        }
        None => crate::render::fallback_lines(&loaded.html),
    };
    crate::output::write_lines(&mut io::stdout().lock(), &lines, styled)
}

/// Report subresources print mode did not fetch.
fn report_issues(writer: &mut impl io::Write, issues: &[ResourceIssue]) {
    for issue in issues {
        let _ = writeln!(
            writer,
            "bcode open: skipped {}: {}",
            issue.url, issue.reason
        );
    }
}

const fn effective_color(explicit: Option<ColorMode>, no_color: bool) -> ColorMode {
    match explicit {
        Some(mode) => mode,
        None if no_color => ColorMode::Never,
        None => ColorMode::Always,
    }
}

impl ColorMode {
    const fn uses_styles(self, stdout_is_terminal: bool, interactive: bool) -> bool {
        match self {
            Self::Always => true,
            Self::Auto => stdout_is_terminal || interactive,
            Self::Never => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse<const N: usize>(args: [&str; N]) -> OpenCli {
        let matches = OpenCli::command().try_get_matches_from(args).unwrap();
        OpenCli::from_arg_matches(&matches).unwrap()
    }

    #[test]
    fn a_configuration_that_cannot_be_read_opens_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("bcode.toml");
        let load = |text: &str| {
            std::fs::write(&path, text).unwrap();
            open_config(bcode_config::load_config_from_paths(std::slice::from_ref(
                &path,
            )))
        };
        let settings = "[page]\njs = \"off\"\n[page.sources]\ndeny = [\"cdn.example\"]\n";
        let read = load(settings).unwrap();
        assert!(!read.settings.scripts);
        assert_eq!(read.rules.deny, ["cdn.example"]);
        let error = load(&format!("{settings}broken =\n")).err().unwrap();
        assert!(
            error.to_string().contains("configuration cannot be read"),
            "{error}"
        );
    }

    #[test]
    fn parses_targets_modes_and_colors() {
        let cli = parse(["open", "page.html"]);
        assert_eq!(cli.target.as_deref(), Some("page.html"));
        assert!(!cli.interactive);
        let cli = parse(["open", "-i", "--color", "never", "https://example.com"]);
        assert!(cli.interactive);
        assert_eq!(cli.color, Some(ColorMode::Never));
        let cli = parse(["open", "--width", "40", "-"]);
        assert_eq!(cli.width, Some(40));
        assert_eq!(cli.target.as_deref(), Some("-"));
    }

    #[test]
    fn color_follows_read_semantics() {
        assert_eq!(effective_color(None, false), ColorMode::Always);
        assert_eq!(effective_color(None, true), ColorMode::Never);
        assert_eq!(
            effective_color(Some(ColorMode::Always), true),
            ColorMode::Always
        );
        assert!(ColorMode::Always.uses_styles(false, false));
        assert!(!ColorMode::Auto.uses_styles(false, false));
        assert!(ColorMode::Auto.uses_styles(true, false));
        assert!(!ColorMode::Never.uses_styles(true, true));
    }

    #[test]
    fn a_missing_target_needs_piped_stdin() {
        assert!(resolve_target(None, true).is_err());
        assert_eq!(resolve_target(None, false).unwrap(), Target::Stdin);
    }

    #[test]
    fn skipped_resources_are_reported() {
        let mut out = Vec::new();
        report_issues(
            &mut out,
            &[ResourceIssue {
                url: "https://x.example/a.js".to_owned(),
                reason: "denied by [page] sources".to_owned(),
            }],
        );
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "bcode open: skipped https://x.example/a.js: denied by [page] sources\n"
        );
    }
}
