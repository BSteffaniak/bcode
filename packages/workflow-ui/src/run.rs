//! Standalone use: a terminal guard and a BMUX runtime loop around [`WorkflowUi`].
//!
//! Embedding hosts drive [`WorkflowUi`] from their own loop instead; this is the loop for a
//! process that owns its terminal (`bcode workflows` and `bcode-workflows`).

use std::sync::{Arc, OnceLock};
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

use crate::app::{UiOptions, WorkflowUi};
use crate::host::WorkflowUiHost;

/// Inputs of [`run`].
pub struct RunOptions {
    /// The host.
    pub host: Arc<dyn WorkflowUiHost>,
    /// How the UI starts.
    pub ui: UiOptions,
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
}

const FRAME_TIMER: &str = "workflows.frame";

struct App {
    ui: WorkflowUi,
    handle: Arc<OnceLock<RuntimeHandle<Msg>>>,
}

impl App {
    fn schedule(&mut self, now: Instant) {
        if let (Some(at), Some(handle)) = (self.ui.advance(now), self.handle.get()) {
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
                self.ui.poll(now);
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
            RuntimeEvent::Timer(_) => {
                self.ui.poll(now);
                Update::redraw()
            }
        };
        self.schedule(now);
        Ok(update)
    }
}

fn paint(app: &mut App, cx: &mut PaintCx<'_, '_>) {
    app.ui.paint(cx, Instant::now());
}

type Presenter = TerminalPresenter<std::io::Stdout, fn(&mut App, &mut PaintCx<'_, '_>)>;

/// Run the UI on this process's terminal until the user quits.
///
/// # Errors
///
/// * [`RunError::Terminal`] when the terminal cannot be entered or written.
/// * [`RunError::Runtime`] when the loop fails.
pub async fn run(options: RunOptions) -> Result<(), RunError> {
    let terminal_error = |error: std::io::Error| RunError::Terminal(error.to_string());
    let guard = TerminalGuard::enter(std::io::stdout()).map_err(terminal_error)?;
    let size = terminal_size().map_err(terminal_error)?;
    let terminal = Terminal::new(std::io::stdout(), Rect::new(0, 0, size.width, size.height));
    let presenter: Presenter = TerminalPresenter::new(terminal, paint);
    let handle_cell = Arc::new(OnceLock::new());
    let host = options.host.clone();
    let app = App {
        ui: WorkflowUi::new(options.host, options.ui),
        handle: handle_cell.clone(),
    };
    let (runtime, handle) = Runtime::new(app, presenter, RuntimeConfig::default());
    let _ = handle_cell.set(handle.clone());
    let wake = handle.clone();
    host.connect_redraw(Arc::new(move || {
        let _ = wake.send_latest(MessageKey::new("workflows.wake"), Msg::Wake);
    }));
    let input_handle = handle.clone();
    let input = tokio::spawn(async move {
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
    let result = Box::pin(runtime.run()).await;
    input.abort();
    let _ = input.await;
    drop(guard);
    match result {
        Ok(_) => Ok(()),
        Err(bmux_tui_runtime::RuntimeError::Program { error, .. }) => Err(RunError::Runtime(error)),
        Err(bmux_tui_runtime::RuntimeError::Presenter { error, .. }) => {
            Err(RunError::Terminal(error.to_string()))
        }
    }
}

/// [`run`] on a new multi-threaded tokio runtime, for callers without one.
///
/// # Errors
///
/// * [`RunError`] as [`run`], and [`RunError::Runtime`] when the tokio runtime cannot start.
pub fn run_blocking(options: RunOptions) -> Result<(), RunError> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| RunError::Runtime(error.to_string()))?
        .block_on(run(options))
}

/// Paint one frame of `ui` headlessly into a cell buffer, recording hit regions, as a
/// presented frame would. For tests and previews.
#[must_use]
pub fn render_buffer(
    ui: &mut WorkflowUi,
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
pub fn render_text(ui: &mut WorkflowUi, width: u16, height: u16, now: Instant) -> Vec<String> {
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
