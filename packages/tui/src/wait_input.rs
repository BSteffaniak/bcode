//! What is typed while the shell waits for something, without a view that reads the terminal.

use std::convert::Infallible;
use std::io;
use std::sync::Arc;

use bmux_tui::event::Event;
use bmux_tui_runtime::{
    PresentReport, Presenter, Program, ResetReason, Runtime, RuntimeConfig, RuntimeEvent,
    TerminalInput, Update,
};
use tokio::sync::mpsc;

use crate::root_program::{INPUT_STOPPED, InputGate, run_with_input};

/// Terminal events that somebody waits for beside something else.
pub trait WaitInput {
    /// The next event, or `None` once the terminal is not read any more and everything that was
    /// read is taken.
    fn recv(&mut self) -> impl Future<Output = Option<io::Result<Event>>> + Send;

    /// Read no more. What was read already still comes out of [`Self::recv`], and may have to be
    /// taken there before the reading can end.
    fn finish(&mut self);
}

/// The terminal, read in the same way as for a view, so that its reading ends without a loss too.
pub struct TerminalWaitInput {
    events: mpsc::UnboundedReceiver<io::Result<Event>>,
    gate: Arc<InputGate>,
    task: tokio::task::JoinHandle<()>,
}

impl TerminalWaitInput {
    /// Begin to read the terminal.
    #[must_use]
    pub fn start() -> Self {
        let (sender, events) = mpsc::unbounded_channel();
        let gate = Arc::<InputGate>::default();
        let (runtime, handle) = Runtime::new(PassOn(sender), Nowhere, RuntimeConfig::default());
        let asked = Arc::clone(&gate);
        let task = tokio::spawn(async move {
            let read = || TerminalInput::start::<PassOn>(handle.clone(), |error| error);
            // The sender goes last, when nobody reads the terminal any more.
            let _end = run_with_input(Box::pin(runtime.run()), &handle, &asked, read).await;
        });
        Self { events, gate, task }
    }
}

/// Passes terminal events on, as the runtime admits them.
struct PassOn(mpsc::UnboundedSender<io::Result<Event>>);

impl Program for PassOn {
    type Message = io::Error;
    type Error = Infallible;

    fn update(&mut self, event: RuntimeEvent<io::Error>) -> Result<Update<io::Error>, Infallible> {
        let passed_on = match event {
            RuntimeEvent::Terminal(Event::User(tag)) if tag == INPUT_STOPPED => {
                return Ok(Update::exit());
            }
            RuntimeEvent::Terminal(event) => self.0.send(Ok(event)),
            RuntimeEvent::Message(error) => self.0.send(Err(error)),
            RuntimeEvent::Timer(_) => Ok(()),
        };
        // Without a receiver nobody waits any more.
        Ok(passed_on.map_or_else(|_| Update::exit(), |()| Update::none()))
    }
}

/// The screen of a wait is painted by whoever waits.
struct Nowhere;

impl Presenter<PassOn> for Nowhere {
    type Error = Infallible;

    fn reset(&mut self, _reason: ResetReason) {}

    fn present(&mut self, _program: &mut PassOn) -> Result<PresentReport, Infallible> {
        Ok(PresentReport::default())
    }
}

impl WaitInput for TerminalWaitInput {
    async fn recv(&mut self) -> Option<io::Result<Event>> {
        self.events.recv().await
    }

    fn finish(&mut self) {
        self.gate.ask_to_stop();
    }
}

impl Drop for TerminalWaitInput {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
impl WaitInput for bmux_tui_runtime::ManagedTerminalInput {
    async fn recv(&mut self) -> Option<io::Result<Event>> {
        Self::recv(self).await.and_then(Result::transpose)
    }

    fn finish(&mut self) {}
}
