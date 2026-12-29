//! Terminal frontends that fail while the terminal runs.
//!
//! A failure costs the terminal what the plugin showed, never itself: the parts that talk with a
//! loaded frontend report here why they ended, and the presentation tells the user once.

use std::sync::{Arc, Mutex};

use bmux_tui_runtime::InvalidationSignal;

/// Most failures that wait to be told; the parts of one frontend are few.
const MAX_WAITING: usize = 64;
/// Most characters of a reason, which can hold a plugin's own words.
const MAX_REASON_CHARACTERS: usize = 400;

/// A terminal frontend that failed, or a part of one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrontendFailure {
    /// Plugin the frontend belongs to.
    pub plugin_id: String,
    /// What happened.
    pub reason: String,
    /// Whether all of the frontend ended. Otherwise its other parts go on.
    pub stopped: bool,
}

impl std::fmt::Display for FrontendFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            plugin_id, reason, ..
        } = self;
        if self.stopped {
            write!(
                f,
                "the terminal frontend of plugin '{plugin_id}' stopped: {reason}; its screens, \
                 cards and status are gone until Bcode starts again"
            )
        } else {
            write!(
                f,
                "the terminal frontend of plugin '{plugin_id}' failed: {reason}"
            )
        }
    }
}

/// Text of a plugin as one line of bounded length without control characters, which could
/// change the terminal.
pub(super) fn one_line(text: &str) -> String {
    text.split(|character: char| character.is_whitespace() || character.is_control())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_REASON_CHARACTERS)
        .collect()
}

/// Failures of parts that were not told yet, as plugin and reason.
#[derive(Clone, Default)]
pub(super) struct FailureReports(Arc<Mutex<Vec<(String, String)>>>);

impl FailureReports {
    /// What the parts of `plugin` report with. `ready` wakes the frame loop.
    pub(super) fn of(&self, plugin: &str, ready: InvalidationSignal) -> FailureReporter {
        FailureReporter {
            plugin: plugin.to_owned(),
            reports: self.clone(),
            ready,
        }
    }

    pub(super) fn add(&self, plugin: &str, reason: &str) {
        if let Ok(mut reports) = self.0.lock()
            && reports.len() < MAX_WAITING
        {
            reports.push((plugin.to_owned(), one_line(reason)));
        }
    }

    pub(super) fn take(&self) -> Vec<(String, String)> {
        self.0
            .lock()
            .map_or_else(|_| Vec::new(), |mut reports| std::mem::take(&mut reports))
    }
}

/// How a part of one loaded frontend says why it ended.
#[derive(Clone)]
pub(super) struct FailureReporter {
    plugin: String,
    reports: FailureReports,
    ready: InvalidationSignal,
}

impl FailureReporter {
    /// The plugin whose frontend it is.
    pub(super) fn plugin(&self) -> &str {
        &self.plugin
    }

    pub(super) fn report(&self, reason: &str) {
        self.reports.add(&self.plugin, reason);
        self.ready.request();
    }
}

#[cfg(test)]
impl FailureReporter {
    pub(super) fn unheard() -> Self {
        FailureReports::default().of("test.fixture", InvalidationSignal::default())
    }
}
