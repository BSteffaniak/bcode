//! Terminal ownership, the runtime loop, and handing the terminal to external programs.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bcode_git::{CommandLog, Repository};
use bcode_tui_theme::appearance::{AppearanceSources, AppearanceWatcher, VariantPreference};
use bcode_tui_theme::picker::LiveAppearance;
use bmux_tui::capabilities::{TerminalBackground, TerminalCapabilities};
use bmux_tui::component::{Constraints, LayoutCx};
use bmux_tui::geometry::{Rect, Size};
use bmux_tui::terminal::Terminal;
use bmux_tui::terminal_io::{TerminalGuard, terminal_size};
use bmux_tui_runtime::{Runtime, RuntimeConfig, TerminalPresenter};

use crate::app::{App, Msg};
use crate::config::LoadedConfig;
use crate::host::GitUiHost;
use crate::keymap::Keymap;
use crate::theme::GitTheme;
use crate::view::{Frame, tree};

/// Inputs for [`run`].
pub struct RunOptions {
    /// Directory inside the repository.
    pub path: PathBuf,
    /// Loaded configuration.
    pub config: LoadedConfig,
    /// Host capabilities.
    pub host: Arc<dyn GitUiHost>,
    /// Message for the first commit editor of the session; the binaries pass
    /// `$BCODE_GIT_COMMIT_MSG` (see [`commit_message_from_env`]). Ignored unless
    /// `commit.prefill` is on and `commit.sources` includes `env`.
    pub commit_message: Option<String>,
    /// Where panel layouts are remembered; `None` uses the default state directory. When
    /// set, cached pull requests are kept in its `pull-requests` directory too.
    pub state_dir: Option<PathBuf>,
    /// Where pull requests come from (for example `bcode_forge::GitHub`); `None` turns them
    /// off. Ignored when `pull_requests.enabled` is false.
    pub pull_requests: Option<Arc<dyn bcode_forge_models::PullRequestSource>>,
    /// How to start the shared daemon (see [`daemon_launch`]); `None` never uses one. Its
    /// socket lives in `state_dir` (or the default state directory).
    pub daemon: Option<bcode_git_daemon::Launch>,
}

/// How often the appearance watcher checks its files for changes.
const APPEARANCE_INTERVAL: Duration = Duration::from_millis(750);

/// What the theme is resolved from, and how to read it again.
#[derive(Debug, Clone)]
pub struct AppearanceInputs {
    /// The sources the current theme was resolved from.
    pub sources: AppearanceSources,
    /// Directory configuration is loaded for.
    pub start: PathBuf,
    /// Command-line configuration layers.
    pub options: crate::config::ConfigOptions,
    /// The appearance presented, shared by the watcher and the appearance picker.
    pub live: Arc<LiveAppearance>,
    /// The user state file, where the appearance picker saves the git UI's own choice.
    pub state_file: PathBuf,
}

impl AppearanceInputs {
    /// Ask the terminal for its colors when the variant follows it, then [`Self::watch`].
    fn start(
        &self,
        handle: bmux_tui_runtime::RuntimeHandle<Msg>,
        root: PathBuf,
    ) -> AppearanceWatcher {
        if self.sources.configured.variant == VariantPreference::Auto {
            // Replies arrive as terminal input; terminals that ignore the query never answer
            // and nothing waits on them.
            let mut stdout = std::io::stdout();
            let _ = std::io::Write::write_all(
                &mut stdout,
                bmux_tui::capabilities::TerminalColorReport::QUERY,
            )
            .and_then(|()| std::io::Write::flush(&mut stdout));
        }
        self.watch(handle, root)
    }

    /// Present the git UI's appearance (its own saved choice, else bcode's) while the session
    /// runs: restyle when configuration, the saved appearance or theme files change, or when
    /// the terminal reports its background. Results wait while the appearance picker
    /// previews, and results read before the picker's last apply are dropped
    /// ([`LiveAppearance::offer`]).
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    fn watch(
        &self,
        handle: bmux_tui_runtime::RuntimeHandle<Msg>,
        root: PathBuf,
    ) -> AppearanceWatcher {
        let Self {
            start,
            options,
            live,
            ..
        } = self.clone();
        let runtime = tokio::runtime::Handle::current();
        AppearanceWatcher::spawn(
            self.sources.clone(),
            TerminalCapabilities::detect().background,
            APPEARANCE_INTERVAL,
            move || {
                crate::config::appearance_sources(
                    &crate::config::load_with(&start, &options),
                    &root,
                )
            },
            move |resolution| {
                // Recorded under the lock; the app presents the latest appearance itself, so a
                // message that arrives after a preview started or a choice was applied changes
                // nothing.
                if live.offer(resolution, |_| {}) {
                    // The watcher thread is outside the runtime, so it may wait for room.
                    let _ = runtime.block_on(handle.send(Msg::Appearance));
                }
            },
        )
    }
}

/// Hidden argument of the binaries that makes them serve as the shared daemon on the
/// socket path that follows it.
pub const DAEMON_ARGUMENT: &str = "--git-daemon";

/// How to start the shared daemon, or `None` when the running executable cannot be found.
///
/// It is the running executable with `prefix` (the arguments that reach the git client, such
/// as the `git` subcommand of `bcode`) and [`DAEMON_ARGUMENT`].
#[must_use]
pub fn daemon_launch(prefix: &[&str]) -> Option<bcode_git_daemon::Launch> {
    bcode_git_daemon::Launch::current_exe(prefix.iter().copied().chain([DAEMON_ARGUMENT])).ok()
}

/// Stop every shared daemon of `state_dir` (else the default state directory), of every build.
///
/// Each is asked to exit, and terminated by signal when it does not (an older or stuck
/// daemon). A socket nothing listens on is removed, which is no failure. What listens but does
/// not answer the greeting, or refuses it, is neither signalled nor loses its socket: stopping
/// it fails. Clients keep running and serve themselves. Returns one line per socket found, and
/// whether none failed. Without a state directory, returns one line saying so, and `false`.
#[must_use]
pub fn stop_daemons(state_dir: Option<PathBuf>) -> (Vec<String>, bool) {
    #[cfg(unix)]
    {
        let Some(state) = state_dir.or_else(bcode_git_daemon::default_state_dir) else {
            return (vec!["no state directory to look in".into()], false);
        };
        let mut all = true;
        let lines = bcode_git_daemon::control::stop_all(&state)
            .into_iter()
            .map(|(found, outcome)| {
                all &= !matches!(outcome, bcode_git_daemon::control::Outcome::Failed(_));
                match found.pid {
                    Some(pid) => format!("daemon {pid} ({}): {outcome}", found.socket.display()),
                    None => format!("{}: {outcome}", found.socket.display()),
                }
            })
            .collect();
        (lines, all)
    }
    #[cfg(not(unix))]
    {
        let _ = state_dir;
        (Vec::new(), true)
    }
}

/// Serve as the shared daemon on `socket` until idle (`idle` overrides how long that takes).
///
/// # Errors
/// * [`RunError::Terminal`] when the socket cannot be served, or on platforms without Unix
///   domain sockets.
pub fn serve_daemon(socket: PathBuf, idle: Option<Duration>) -> Result<(), RunError> {
    #[cfg(unix)]
    {
        let mut options = bcode_git_daemon::server::ServeOptions::new(socket);
        if let Some(idle) = idle {
            options.idle = idle;
        }
        bcode_git_daemon::server::serve(&options)
            .map_err(|error| RunError::Terminal(error.to_string()))
    }
    #[cfg(not(unix))]
    {
        let _ = (socket, idle);
        Err(RunError::Terminal(
            "the bcode-git daemon needs Unix domain sockets".into(),
        ))
    }
}

/// Environment variable holding a commit message to prefill.
pub const COMMIT_MESSAGE_ENV: &str = "BCODE_GIT_COMMIT_MSG";

/// The `BCODE_GIT_COMMIT_MSG` environment variable, when set and not blank.
#[must_use]
pub fn commit_message_from_env() -> Option<String> {
    std::env::var(COMMIT_MESSAGE_ENV)
        .ok()
        .filter(|message| !message.trim().is_empty())
}

/// Failure starting or running the UI.
#[derive(Debug)]
pub enum RunError {
    /// The path is not a repository.
    Repository(String),
    /// Invalid keybinding configuration.
    Keymap(String),
    /// Terminal or runtime failure.
    Terminal(String),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Repository(message) | Self::Keymap(message) | Self::Terminal(message) => {
                formatter.write_str(message)
            }
        }
    }
}

impl std::error::Error for RunError {}

/// Worktree root containing `path`, if any.
#[must_use]
pub fn find_repo_root(path: &Path) -> Option<PathBuf> {
    Repository::discover(path, CommandLog::default())
        .ok()
        .map(|repo| repo.root().to_owned())
}

/// Render the current state into plain text rows, without a terminal, and commit the frame's
/// hit regions as a presented frame would. Intended for tests and previews; styles are
/// discarded.
#[must_use]
pub fn render_text(app: &mut App, width: u16, height: u16) -> Vec<String> {
    let buffer = render_buffer(app, width, height);
    (0..height)
        .map(|y| {
            buffer
                .row_symbols(y)
                .unwrap_or_default()
                .trim_end()
                .to_owned()
        })
        .collect()
}

/// Render one frame headlessly into a cell buffer (symbols and styles), recording hit regions.
#[must_use]
pub fn render_buffer(app: &mut App, width: u16, height: u16) -> bmux_tui::buffer::Buffer {
    let mut buffer = bmux_tui::buffer::Buffer::empty(Rect::new(0, 0, width, height));
    let mut frame = bmux_tui::frame::Frame::new(&mut buffer);
    {
        let mut cx = bmux_tui::paint::PaintCx::new(&mut frame);
        paint(app, &mut cx);
    }
    *app.hits.borrow_mut() = frame.hits().clone();
    drop(frame);
    buffer
}

/// Build application state without touching the terminal.
///
/// # Errors
/// * [`RunError::Repository`] when `path` is not inside a git worktree.
/// * [`RunError::Keymap`] when keybinding overrides or custom command keys are invalid.
pub fn build_app(options: RunOptions) -> Result<App, RunError> {
    let repo = Repository::discover(&options.path, CommandLog::default())
        .map_err(|error| RunError::Repository(error.to_string()))?;
    let loaded = options.config;
    let extra = loaded
        .ui
        .custom_commands
        .iter()
        .enumerate()
        .map(|(index, command)| bcode_keymap::KeymapAction {
            id: format!("bcode.git.custom.{index}"),
            scope: command.scope.clone(),
            description: command
                .description
                .clone()
                .unwrap_or_else(|| command.command.clone()),
            defaults: vec![command.key.clone()],
        })
        .collect();
    let keymap = Keymap::new(extra, loaded.keybindings.clone())
        .map_err(|error| RunError::Keymap(format!("invalid git keybindings: {error}")))?;
    let sources = crate::config::appearance_sources(&loaded, repo.root());
    let resolution = sources.resolve(TerminalCapabilities::detect().background);
    let (theme, theme_diagnostics) = GitTheme::from_resolution(&resolution);
    let mut diagnostics = loaded.diagnostics.clone();
    diagnostics.extend(theme_diagnostics);
    let mut app = App::new(repo, loaded.ui, keymap, theme, options.host, diagnostics);
    app.appearance = Some(AppearanceInputs {
        sources,
        start: options.path.clone(),
        options: loaded.options,
        live: Arc::new(LiveAppearance::new(resolution)),
        state_file: loaded.state_file,
    });
    app.env_message = options.commit_message;
    let cache = options
        .state_dir
        .as_ref()
        .map_or_else(crate::pulls::default_cache_dir, |dir| {
            Some(dir.join("pull-requests"))
        });
    app.daemon = options.daemon.and_then(|launch| {
        let state = options
            .state_dir
            .clone()
            .or_else(bcode_git_daemon::default_state_dir)?;
        Some(bcode_git_daemon::ClientOptions::new(
            bcode_git_daemon::socket_path(&state),
            Some(launch),
        ))
    });
    let source = options
        .pull_requests
        .filter(|_| app.config.pull_requests.enabled);
    app.pulls = crate::pulls::PullRequests::new(source, cache);
    // Layouts are remembered for the directory the client was started in.
    if app.config.layout.remember {
        let launch = std::path::absolute(&options.path).unwrap_or_else(|_| options.path.clone());
        let store = options
            .state_dir
            .or_else(crate::panels::default_store_dir)
            .map(|dir| crate::panels::store_file(&dir, &launch));
        app.panels = crate::panels::Panels::new(&app.config.layout, &app.layout.windows, store);
        app.resume_session();
    }
    // Includes problems found while resolving the layout and commit settings.
    if let Some(first) = app.diagnostics.first().cloned() {
        app.toast(first, true);
    }
    Ok(app)
}

fn paint(app: &mut App, cx: &mut bmux_tui::paint::PaintCx<'_, '_>) {
    let area = cx.area();
    app.size.set((area.width, area.height));
    let frame = Frame::new(app);
    let root = tree(app, &frame);
    let layout = root.layout(
        Constraints::tight(Size::new(area.width, area.height)),
        &mut LayoutCx::default(),
    );
    root.paint(&layout, cx);
    // Pointer input reaches the panel layout through the node and area this frame placed it in.
    let placed = bmux_tui::component::EventCx::new(&layout);
    let panels = bmux_tui::component::LayoutId::new(crate::panels::ID);
    *app.panels_painted.borrow_mut() = layout
        .find(&panels)
        .cloned()
        .zip(placed.find_visible_rect(&panels));
    // Pointer input inside the popup's panel belongs to the popup.
    app.popup_area
        .set(placed.find_visible_rect(&bmux_tui::component::LayoutId::new("popup.surface")));
    // Wheel, scrollbar and paging input scroll lists through the geometry painted here.
    *app.painted.borrow_mut() = crate::scroll::capture(app, &layout, &placed);
}

fn commit(app: &mut App, hits: &bmux_tui::hit::HitMap, _focus: &bmux_tui::focus::FocusTrap) {
    *app.hits.borrow_mut() = hits.clone();
}

type Presenter = TerminalPresenter<
    std::io::Stdout,
    fn(&mut App, &mut bmux_tui::paint::PaintCx<'_, '_>),
    fn(&mut App, &bmux_tui::hit::HitMap, &bmux_tui::focus::FocusTrap),
>;

/// Run the UI until the user quits.
///
/// # Errors
/// * [`RunError`] for repository, keybinding, terminal or runtime failures.
///
/// # Panics
/// * When polled outside a Tokio runtime.
pub async fn run(options: RunOptions) -> Result<(), RunError> {
    let mut app = build_app(options)?;
    loop {
        let (returned, error) = Box::pin(session_on_ui_runtime(app)).await?;
        app = returned;
        if let Some(error) = error {
            return Err(RunError::Terminal(error));
        }
        match app.take_external() {
            Some(external) if !app.quitting() => {
                run_external(&external.command, &external.cwd, external.pause);
                app.main_requested = None;
            }
            _ => break,
        }
    }
    for diagnostic in &app.diagnostics {
        if diagnostic.starts_with("input") {
            eprintln!("bcode git: {diagnostic}");
        }
    }
    Ok(())
}

/// Run [`session`] on its own thread, on `switchy_async`'s runtime, which bmux's terminal UI
/// runtime runs on. The thread also enters the caller's Tokio runtime, which the app's own work
/// (git commands on the blocking pool, file watches, timers) keeps using.
async fn session_on_ui_runtime(app: App) -> Result<(App, Option<String>), RunError> {
    let tokio = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let _tokio = tokio.enter();
        let runtime = switchy_async::runtime::Builder::new()
            .build()
            .map_err(|error| RunError::Terminal(error.to_string()))?;
        runtime.block_on(session(app))
    })
    .await
    .map_err(|error| RunError::Terminal(error.to_string()))?
}

/// One terminal session; returns when the user quits or an external program is requested.
async fn session(mut app: App) -> Result<(App, Option<String>), RunError> {
    let terminal_error = |error: std::io::Error| RunError::Terminal(error.to_string());
    let guard = TerminalGuard::enter(std::io::stdout()).map_err(terminal_error)?;
    let size = terminal_size().map_err(terminal_error)?;
    let terminal = Terminal::new(std::io::stdout(), Rect::new(0, 0, size.width, size.height));
    let presenter: Presenter = TerminalPresenter::with_commit(terminal, paint, commit);
    let (live_sender, mut live_updates) = tokio::sync::mpsc::unbounded_channel();
    let (live, unshared) = start_live(
        &app,
        Arc::new(move |update| {
            let _ = live_sender.send(update);
        }),
    );
    // Serving itself works just as well, so why sharing failed is kept, not shown.
    app.diagnostics.extend(unshared);
    app.set_watching(live.watching());
    app.set_live_session(live);
    let (animating, frame_ms) = app.animation();
    let appearance = app.appearance.clone();
    let root = app.repo.root().to_path_buf();
    let (runtime, handle) = Runtime::new(app, presenter, RuntimeConfig::default());
    let watcher = appearance.map(|inputs| inputs.start(handle.clone(), root));
    let reporter = watcher.as_ref().map(AppearanceWatcher::background_reporter);

    let input = spawn_input(handle.clone(), reporter);
    let tick_handle = handle.clone();
    let tick = switchy_async::task::spawn(async move {
        loop {
            switchy_async::time::sleep(Duration::from_millis(120)).await;
            if tick_handle.send(Msg::Tick).await.is_err() {
                break;
            }
        }
    });
    // Animation frames (spinners, flashing rows), only while something animates.
    let frame_handle = handle.clone();
    let frames = switchy_async::task::spawn(async move {
        loop {
            let interval = frame_ms.load(std::sync::atomic::Ordering::Relaxed);
            switchy_async::time::sleep(Duration::from_millis(interval.max(1))).await;
            if animating.load(std::sync::atomic::Ordering::Relaxed)
                && frame_handle.send(Msg::Frame).await.is_err()
            {
                break;
            }
        }
    });
    let live_handle = handle.clone();
    let forward = switchy_async::task::spawn(async move {
        while let Some(update) = live_updates.recv().await {
            if live_handle.send(Msg::Live(Box::new(update))).await.is_err() {
                break;
            }
        }
    });
    let _ = handle.send(Msg::Metadata).await;

    let result = Box::pin(runtime.run()).await;
    drop(watcher);
    input.abort();
    let _ = input.await;
    tick.abort();
    frames.abort();
    forward.abort();
    let (app, error) = match result {
        Ok(output) => (output.program, None),
        Err(bmux_tui_runtime::RuntimeError::Program { error, output, .. }) => {
            (output.program, Some(error))
        }
        Err(bmux_tui_runtime::RuntimeError::Presenter { error, output, .. }) => {
            (output.program, Some(error.to_string()))
        }
    };
    drop(guard);
    Ok((app, error))
}

/// Forward terminal input to the runtime, reporting the terminal's background to `reporter`.
fn spawn_input(
    input_handle: bmux_tui_runtime::RuntimeHandle<Msg>,
    reporter: Option<bcode_tui_theme::appearance::BackgroundReporter>,
) -> switchy_async::task::JoinHandle<()> {
    switchy_async::task::spawn(async move {
        let mut input = bmux_tui_runtime::ManagedTerminalInput::start(64);
        loop {
            match input.recv().await {
                Some(Ok(Some(event))) => {
                    if let (Some(reporter), bmux_tui::event::Event::User(tag)) = (&reporter, &event)
                        && tag == bmux_tui_runtime::TERMINAL_COLORS_EVENT
                    {
                        let background = input.terminal_colors().background_appearance();
                        if background != TerminalBackground::Unknown {
                            reporter.report(background);
                        }
                    }
                    if input_handle.send_terminal(event).await.is_err() {
                        break;
                    }
                }
                Some(Ok(None)) => {}
                Some(Err(error)) => {
                    let _ = input_handle
                        .send(Msg::InputFailed(format!("input: {error}")))
                        .await;
                    break;
                }
                None => break,
            }
        }
        input.shutdown().await;
    })
}

/// Live state for this session: from the shared daemon when configured and reachable, else
/// served in this process (with why the daemon could not serve it).
fn start_live(
    app: &App,
    sink: bcode_git_live::UpdateSink,
) -> (Box<dyn bcode_git_live::LiveSession>, Option<String>) {
    let refresh = &app.config.refresh;
    let source = refresh.watch.then(|| refresh.watcher.into());
    let config = app.live_config();
    // Without watching there is nothing to share.
    if refresh.watch
        && refresh.daemon
        && let Some(options) = &app.daemon
    {
        match bcode_git_daemon::DaemonSession::connect(
            options,
            &app.repo,
            config,
            source,
            sink.clone(),
        ) {
            Ok(session) => return (Box::new(session), None),
            Err(error) => {
                let session = bcode_git_live::LocalSession::start(&app.repo, config, source, sink);
                return (Box::new(session), Some(error.to_string()));
            }
        }
    }
    (
        Box::new(bcode_git_live::LocalSession::start(
            &app.repo, config, source, sink,
        )),
        None,
    )
}

fn run_external(command: &crate::popup::ExternalCommand, cwd: &Path, pause: bool) {
    let status = command.process().current_dir(cwd).status();
    if let Err(error) = &status {
        eprintln!("bcode git: failed to run {command:?}: {error}");
    }
    if pause || !status.is_ok_and(|status| status.success()) {
        use std::io::{BufRead as _, Write as _};
        print!("\nPress enter to return to bcode git… ");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        let _ = std::io::stdin().lock().read_line(&mut line);
    }
}
