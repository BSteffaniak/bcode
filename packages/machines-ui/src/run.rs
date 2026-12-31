//! Standalone use: a terminal guard and a BMUX runtime loop around [`MachinesUi`].
//!
//! Embedding hosts drive [`MachinesUi`] from their own loop instead; this is the loop for a
//! process that owns its terminal, such as `bcode machine`.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use bmux_tui::event::Event;
use bmux_tui::geometry::Rect;
use bmux_tui::paint::PaintCx;
use bmux_tui::terminal::Terminal;
use bmux_tui::terminal_io::{TerminalGuard, terminal_size};
use bmux_tui_runtime::{
    MessageKey, Program, Runtime, RuntimeConfig, RuntimeEvent, RuntimeHandle, TerminalPresenter,
    TimerId, Update,
};
use tokio::sync::{mpsc, oneshot};

use crate::app::MachinesUi;
use crate::host::{HostError, HostFuture, MachinesHost};

/// Inputs of [`run`].
pub struct RunOptions {
    /// The host.
    pub host: Arc<dyn MachinesHost>,
    /// Commands the host wants run on the terminal, such as opening a session.
    pub handoff: Option<HandoffRequests>,
}

/// A program the standalone loop runs attached to the terminal, suspending the UI meanwhile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalCommand {
    /// The executable.
    pub program: PathBuf,
    /// Its arguments.
    pub args: Vec<String>,
}

struct HandoffRequest {
    command: ExternalCommand,
    done: oneshot::Sender<Result<(), String>>,
}

/// A host's way to run an [`ExternalCommand`] on the terminal the standalone UI owns.
#[derive(Debug, Clone)]
pub struct Handoff {
    requests: mpsc::UnboundedSender<HandoffRequest>,
}

impl std::fmt::Debug for HandoffRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HandoffRequest")
            .field("command", &self.command)
            .finish_non_exhaustive()
    }
}

/// The loop's end of a [`Handoff`], given to [`run`] through [`RunOptions::handoff`].
#[derive(Debug)]
pub struct HandoffRequests {
    requests: mpsc::UnboundedReceiver<HandoffRequest>,
}

/// A connected [`Handoff`] and [`HandoffRequests`].
#[must_use]
pub fn handoff() -> (Handoff, HandoffRequests) {
    let (sender, requests) = mpsc::unbounded_channel();
    (Handoff { requests: sender }, HandoffRequests { requests })
}

impl Handoff {
    /// Run `command` with the terminal handed over. The request is sent at once; the future
    /// resolves when the command has exited, as the UI takes the terminal back.
    ///
    /// # Errors
    ///
    /// The future fails when the [`HandoffRequests`] are dropped, or the command cannot start or
    /// exits unsuccessfully. While they are kept without a [`run`] that takes them, it never
    /// resolves.
    pub fn run(&self, command: ExternalCommand) -> HostFuture<()> {
        let (done, outcome) = oneshot::channel();
        let sent = self.requests.send(HandoffRequest { command, done });
        Box::pin(async move {
            if sent.is_err() {
                return Err(HostError::failed("no terminal to hand over"));
            }
            outcome.await.map_or_else(
                |_| Err(HostError::failed("the terminal was not handed over")),
                |result| result.map_err(HostError::failed),
            )
        })
    }
}

/// Why the standalone UI stopped with an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunError {
    /// The terminal could not be entered, sized or written.
    Terminal(String),
    /// The runtime loop failed.
    Runtime(String),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Terminal(error) => write!(f, "terminal: {error}"),
            Self::Runtime(error) => write!(f, "runtime: {error}"),
        }
    }
}

impl std::error::Error for RunError {}

/// Messages of the standalone loop.
#[derive(Debug)]
enum Msg {
    /// The host asked for a frame: poll its feeds and finished actions.
    Wake,
    /// A command waits for the terminal: leave the runtime so it can run.
    Handoff,
}

const FRAME_TIMER: &str = "machines.frame";

struct App {
    ui: MachinesUi,
    /// The current session's runtime.
    target: WakeTarget,
    /// Set when the runtime stopped to hand the terminal over rather than to quit.
    handing_over: bool,
}

impl App {
    fn schedule(&mut self, now: Instant) {
        if let Some(at) = self.ui.advance(now)
            && let Some(handle) = &*self.target.lock().unwrap_or_else(PoisonError::into_inner)
        {
            handle.schedule_timer(TimerId::new(FRAME_TIMER), at);
        }
    }
}

impl Program for App {
    type Message = Msg;
    type Error = String;

    fn update(&mut self, event: RuntimeEvent<Msg>) -> Result<Update<Msg>, String> {
        let now = Instant::now();
        let update = match event {
            RuntimeEvent::Terminal(event) => {
                let response = self.ui.handle_event(&event, now);
                if response.exit {
                    return Ok(Update::exit());
                }
                if response.redraw || matches!(event, Event::Resize(_)) {
                    Update::redraw()
                } else {
                    Update::none()
                }
            }
            RuntimeEvent::Message(Msg::Wake) => {
                if self.ui.poll(now) {
                    Update::redraw()
                } else {
                    Update::none()
                }
            }
            RuntimeEvent::Message(Msg::Handoff) => {
                self.handing_over = true;
                return Ok(Update::exit());
            }
            RuntimeEvent::Timer(_) => Update::redraw(),
        };
        self.schedule(now);
        Ok(update)
    }
}

fn paint(app: &mut App, cx: &mut PaintCx<'_, '_>) {
    app.ui.paint(cx, Instant::now());
}

type Presenter = TerminalPresenter<std::io::Stdout, fn(&mut App, &mut PaintCx<'_, '_>)>;

/// The runtime of the current terminal session, which redraw requests wake.
type WakeTarget = Arc<Mutex<Option<RuntimeHandle<Msg>>>>;

fn set_target(target: &WakeTarget, handle: Option<RuntimeHandle<Msg>>) {
    *target.lock().unwrap_or_else(PoisonError::into_inner) = handle;
}

/// Environment variable through which a session-resurrection host advertises itself. It
/// admits only the command the shell started, so a launched child runs without it.
const RESURRECTION_HOST_ADVERTISEMENT: &str = "APPLICATION_RESURRECTION_HOST";

/// Keep this process while a program has the terminal, whose interrupt and quit keys reach both.
/// The program itself gets them as ever: what is only handled here is not handed down.
#[cfg(unix)]
fn outlive_interrupts() {
    use tokio::signal::unix::{SignalKind, signal};
    for kind in [SignalKind::interrupt(), SignalKind::quit()] {
        // It stays handled after this. Without it, the program can still be run.
        drop(signal(kind));
    }
}

#[cfg(not(unix))]
const fn outlive_interrupts() {}

/// Run `command` attached to the terminal.
fn run_external(command: &ExternalCommand) -> Result<(), String> {
    outlive_interrupts();
    let status = std::process::Command::new(&command.program)
        .args(&command.args)
        .env_remove(RESURRECTION_HOST_ADVERTISEMENT)
        .status()
        .map_err(|error| format!("{}: {error}", command.program.display()))?;
    if status.success() {
        Ok(())
    } else {
        // Keep the child's diagnostic visible before restoring the alternate screen.
        // Capturing stderr would break interactive programs and retain private output.
        use std::io::IsTerminal as _;
        if status.code().is_some()
            && std::io::stdin().is_terminal()
            && std::io::stderr().is_terminal()
        {
            eprintln!("Command exited with {status}. Press Enter to return to the panel.");
            let _ = std::io::stdin().read_line(&mut String::new());
        }
        Err(format!("Command exited with {status}"))
    }
}

/// Run the UI on this process's terminal until the user quits. Commands sent through the
/// [`Handoff`] of [`RunOptions::handoff`] run with the terminal handed over in between.
///
/// # Errors
///
/// * [`RunError::Terminal`] when the terminal cannot be entered, sized or written.
/// * [`RunError::Runtime`] when the loop fails.
///
/// # Panics
///
/// On a current-thread Tokio runtime.
pub fn run(options: RunOptions) -> Result<(), RunError> {
    let target = WakeTarget::default();
    let wake_target = Arc::clone(&target);
    options.host.connect_redraw(Arc::new(move || {
        if let Some(handle) = &*wake_target.lock().unwrap_or_else(PoisonError::into_inner) {
            let _ = handle.send_latest(MessageKey::new("machines.wake"), Msg::Wake);
        }
    }));
    let mut app = App {
        ui: MachinesUi::new(options.host),
        target: Arc::clone(&target),
        handing_over: false,
    };
    let mut requests = options.handoff.map(|handoff| handoff.requests);
    let mut waiting: Option<HandoffRequest> = None;
    loop {
        let (returned, request) = session_on_ui_runtime(app, &target, requests.as_mut())?;
        app = returned;
        if let Some(request) = request {
            waiting = Some(request);
        }
        if !app.handing_over {
            return Ok(());
        }
        app.handing_over = false;
        if let Some(request) = waiting.take() {
            let result = run_external(&request.command);
            let _ = request.done.send(result);
        }
    }
}

/// Run [`session`] on `switchy_async`'s runtime, which bmux's terminal UI runtime runs on, on
/// this thread (taken out of the caller's multi-threaded Tokio runtime, which stays entered for
/// the UI's own Tokio work).
fn session_on_ui_runtime(
    app: App,
    target: &WakeTarget,
    requests: Option<&mut mpsc::UnboundedReceiver<HandoffRequest>>,
) -> Result<(App, Option<HandoffRequest>), RunError> {
    tokio::task::block_in_place(|| {
        let runtime = switchy_async::runtime::Builder::new()
            .build()
            .map_err(|error| RunError::Runtime(error.to_string()))?;
        runtime.block_on(session(app, target, requests))
    })
}

/// One terminal session; returns the app when the user quits or a command waits for the
/// terminal, with that command's request.
async fn session(
    app: App,
    target: &WakeTarget,
    requests: Option<&mut mpsc::UnboundedReceiver<HandoffRequest>>,
) -> Result<(App, Option<HandoffRequest>), RunError> {
    let terminal_error = |error: std::io::Error| RunError::Terminal(error.to_string());
    let guard = TerminalGuard::enter(std::io::stdout()).map_err(terminal_error)?;
    let size = terminal_size().map_err(terminal_error)?;
    let terminal = Terminal::new(std::io::stdout(), Rect::new(0, 0, size.width, size.height));
    let presenter: Presenter = TerminalPresenter::new(terminal, paint);
    let (runtime, handle) = Runtime::new(app, presenter, RuntimeConfig::default());
    set_target(target, Some(handle.clone()));
    let input_handle = handle.clone();
    let input = switchy_async::task::spawn(async move {
        let mut input = bmux_tui_runtime::ManagedTerminalInput::start(64);
        loop {
            match input.recv().await {
                Some(Ok(Some(event))) => {
                    if input_handle.send_terminal(event).await.is_err() {
                        break;
                    }
                }
                Some(Ok(None)) => {}
                Some(Err(_)) | None => break,
            }
        }
        input.shutdown().await;
    });
    let _ = handle.send(Msg::Wake).await;
    let request_slot: Arc<Mutex<Option<HandoffRequest>>> = Arc::default();
    let result = match requests {
        Some(requests) => {
            let slot = Arc::clone(&request_slot);
            let handoff_handle = handle.clone();
            let watch = async move {
                if let Some(request) = requests.recv().await {
                    *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(request);
                    let _ = handoff_handle.send(Msg::Handoff).await;
                }
                std::future::pending::<()>().await;
            };
            tokio::select! {
                result = Box::pin(runtime.run()) => result,
                () = watch => unreachable!("the handoff watch never ends"),
            }
        }
        None => Box::pin(runtime.run()).await,
    };
    set_target(target, None);
    input.abort();
    let _ = input.await;
    drop(guard);
    let request = request_slot
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    match result {
        Ok(output) => Ok((output.program, request)),
        Err(bmux_tui_runtime::RuntimeError::Program { error, .. }) => Err(RunError::Runtime(error)),
        Err(bmux_tui_runtime::RuntimeError::Presenter { error, .. }) => {
            Err(RunError::Terminal(error.to_string()))
        }
    }
}

/// Paint one frame of `ui` headlessly into a cell buffer, recording hit regions, as a
/// presented frame would. For tests and previews.
#[must_use]
pub fn render_buffer(
    ui: &mut MachinesUi,
    width: u16,
    height: u16,
    now: Instant,
) -> (bmux_tui::buffer::Buffer, bmux_tui::hit::HitMap) {
    let mut buffer = bmux_tui::buffer::Buffer::empty(Rect::new(0, 0, width, height));
    let mut frame = bmux_tui::frame::Frame::new(&mut buffer);
    {
        let mut cx = PaintCx::new(&mut frame);
        ui.paint(&mut cx, now);
    }
    let hits = frame.hits().clone();
    drop(frame);
    (buffer, hits)
}

/// The rows of [`render_buffer`] as text, trailing spaces trimmed.
#[must_use]
pub fn render_text(ui: &mut MachinesUi, width: u16, height: u16, now: Instant) -> Vec<String> {
    let (buffer, _) = render_buffer(ui, width, height, now);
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_interrupt_ends_the_program_on_the_terminal_and_not_the_panel() {
        let run = |script: &str| {
            run_external(&ExternalCommand {
                program: "sh".into(),
                args: vec!["-c".to_owned(), script.to_owned()],
            })
        };
        // As ctrl+c does while the program still connects: it reaches everybody in front.
        assert_eq!(run("kill -INT $PPID; kill -QUIT $PPID"), Ok(()));
        let ended = run("kill -INT $$; sleep 5").expect_err("the program ends by it");
        assert!(ended.contains("signal"), "{ended}");
    }
}
