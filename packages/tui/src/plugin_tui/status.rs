//! Status reporters of enabled frontends, whether they run in this program or beside it.
//!
//! A reporter in this program answers at once. One of a dynamically loaded frontend answers on a
//! worker: the frame loop leaves the status with it, goes on, and writes the answer with the
//! next frame after it arrived. Each answer brings what to write when the session leaves the
//! terminal, so leaving waits for no plugin.

use std::sync::{Arc, Mutex};

use super::failures::FailureReporter;
use bcode_plugin_sdk::definition::ProductExtensions;
use bcode_plugin_sdk::tui::{
    PluginTuiSessionState, PluginTuiSessionStatus, PluginTuiStatusReporter, portable as wire,
};
use bmux_tui_runtime::InvalidationSignal;
use tokio::sync::watch;

/// Most bytes of the title and of the reason that a frontend beside this program is told.
const MAX_TEXT_BYTES: usize = 4096;

/// One enabled plugin's reporter.
#[derive(Clone)]
pub enum StatusReporter {
    /// Its frontend is part of this program.
    Local(Arc<dyn PluginTuiStatusReporter>),
    /// Its frontend was loaded.
    Remote(Arc<RemoteStatus>),
}

impl StatusReporter {
    /// Report `status`. Returns what there is to write already.
    #[must_use]
    pub fn report(&self, status: &PluginTuiSessionStatus) -> Vec<u8> {
        match self {
            Self::Local(reporter) => reporter.report(Some(status)),
            Self::Remote(remote) => {
                remote.report(status);
                Vec::new()
            }
        }
    }

    /// What arrived since the last call.
    #[must_use]
    pub fn take_answer(&self) -> Vec<u8> {
        match self {
            Self::Local(_) => Vec::new(),
            Self::Remote(remote) => remote.take_answer(),
        }
    }

    /// What to write when the session leaves the terminal. Earlier reports are over: an answer
    /// to one that still arrives is not written.
    #[must_use]
    pub fn leave(&self) -> Vec<u8> {
        match self {
            Self::Local(reporter) => reporter.report(None),
            Self::Remote(remote) => remote.leave(),
        }
    }
}

/// The reporter of a dynamically loaded frontend.
pub struct RemoteStatus {
    /// The latest status, with the stay it belongs to. A status that another one replaced
    /// before the worker came to it is not asked about.
    wanted: watch::Sender<Option<(u64, PluginTuiSessionStatus)>>,
    answers: Arc<Mutex<Answers>>,
}

#[derive(Default)]
struct Answers {
    /// Counts how often the session left the terminal.
    stay: u64,
    /// The answer that was not taken yet.
    output: Vec<u8>,
    leave: Vec<u8>,
    /// Whether an answer of this stay was taken, so that there is something to take back.
    shown: bool,
}

impl RemoteStatus {
    /// Start the worker. `ready` tells the frame loop of each answer.
    pub(super) fn start(
        owner: ProductExtensions,
        failures: FailureReporter,
        ready: InvalidationSignal,
        runtime: &tokio::runtime::Handle,
    ) -> Self {
        let (wanted, mut latest) = watch::channel(None::<(u64, PluginTuiSessionStatus)>);
        let answers = Arc::new(Mutex::new(Answers::default()));
        let answered = Arc::clone(&answers);
        runtime.spawn(async move {
            while latest.changed().await.is_ok() {
                let Some((stay, status)) = latest.borrow_and_update().clone() else {
                    continue;
                };
                let answer =
                    super::dynamic::invoke(&owner, wire::Request::ReportStatus { status }).await;
                // A failed operation is not replayed. The last report stays, and leaving still
                // takes it back.
                let (output, leave) = match answer {
                    Ok(wire::Response::StatusReport { output, leave }) => (output, leave),
                    Ok(_) => {
                        failures.report("it reports no more status: the answer does not fit");
                        break;
                    }
                    Err(error) => {
                        failures.report(&format!("it reports no more status: {error}"));
                        break;
                    }
                };
                let Ok(mut answers) = answered.lock() else {
                    break;
                };
                if answers.stay == stay {
                    answers.output = output;
                    answers.leave = leave;
                    drop(answers);
                    ready.request();
                }
            }
        });
        Self { wanted, answers }
    }

    fn report(&self, status: &PluginTuiSessionStatus) {
        let Ok(stay) = self.answers.lock().map(|answers| answers.stay) else {
            return;
        };
        self.wanted.send_replace(Some((stay, bounded(status))));
    }

    /// The frontend ended: take back what it reported.
    pub(super) fn stop(&self) {
        if let Ok(mut answers) = self.answers.lock() {
            // No answer that is on its way counts any more.
            answers.stay += 1;
            answers.output = if std::mem::take(&mut answers.shown) {
                std::mem::take(&mut answers.leave)
            } else {
                Vec::new()
            };
        }
    }

    fn take_answer(&self) -> Vec<u8> {
        self.answers.lock().map_or_else(
            |_| Vec::new(),
            |mut answers| {
                let output = std::mem::take(&mut answers.output);
                answers.shown |= !output.is_empty();
                output
            },
        )
    }

    fn leave(&self) -> Vec<u8> {
        self.answers.lock().map_or_else(
            |_| Vec::new(),
            |mut answers| {
                answers.stay += 1;
                answers.output.clear();
                if std::mem::take(&mut answers.shown) {
                    answers.leave.clone()
                } else {
                    Vec::new()
                }
            },
        )
    }
}

fn bounded(status: &PluginTuiSessionStatus) -> PluginTuiSessionStatus {
    let cut = |text: &str| text[..text.floor_char_boundary(MAX_TEXT_BYTES)].to_owned();
    PluginTuiSessionStatus {
        title: status.title.as_deref().map(cut),
        state: match &status.state {
            PluginTuiSessionState::Idle => PluginTuiSessionState::Idle,
            PluginTuiSessionState::Working => PluginTuiSessionState::Working,
            PluginTuiSessionState::Waiting { reason } => PluginTuiSessionState::Waiting {
                reason: cut(reason),
            },
            PluginTuiSessionState::Failed { reason } => PluginTuiSessionState::Failed {
                reason: cut(reason),
            },
        },
    }
}
