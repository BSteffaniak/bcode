//! The report of BMUX's bundled agents plugin, and the pane's title.
//!
//! A program in a pane reports by writing
//! `OSC 633 ; bmux ; <marker> ; agent ; <state> ; <base64 name> ; <base64 message> BEL` to its
//! terminal. BMUX removes the sequence from the output. The marker is a secret of the pane's
//! execution that BMUX gives to each program in the pane, so BMUX ignores a report with another
//! one. There is no connection that could be slow or break, and no answer.

use std::sync::Arc;

use base64::Engine as _;
use bcode_plugin_sdk::tui::{
    PluginTuiRegistry, PluginTuiSessionState, PluginTuiSessionStatus, PluginTuiStatusReporter,
};

/// The variable in which BMUX gives each program in a pane the pane's marker.
pub const MARKER_ENV: &str = "BMUX_SHELL_MARKER";

/// The name of Bcode's rules in BMUX.
const AGENT: &str = "bcode";

/// Most characters of a title or a message; BMUX cuts a message at 512.
const MAX_TEXT_CHARS: usize = 200;

/// A registry that reports to the pane with `marker`, and is empty without a usable one.
pub fn registry(marker: Option<String>) -> PluginTuiRegistry {
    let mut registry = PluginTuiRegistry::default();
    if let Some(marker) = marker.filter(|marker| is_marker(marker)) {
        registry.register_status_reporter(Arc::new(PaneReporter { marker }));
    }
    registry
}

/// Whether `marker` can stand in the sequence without ending a field of it.
fn is_marker(marker: &str) -> bool {
    !marker.is_empty()
        && marker
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && byte != b';')
}

struct PaneReporter {
    marker: String,
}

impl PluginTuiStatusReporter for PaneReporter {
    fn report(&self, status: Option<&PluginTuiSessionStatus>) -> Vec<u8> {
        let (state, message) = match status.map(|status| &status.state) {
            None => ("release", String::new()),
            // BMUX takes the change from `working` to `idle` as finished.
            Some(PluginTuiSessionState::Idle) => ("idle", String::new()),
            Some(PluginTuiSessionState::Working) => ("working", String::new()),
            Some(PluginTuiSessionState::Waiting { reason }) => ("blocked", plain(reason)),
            // BMUX has no state for a failure, so only the message tells it.
            Some(PluginTuiSessionState::Failed { reason }) => {
                ("idle", plain(&format!("Failed: {reason}")))
            }
        };
        // An empty title takes back the one of a session that leaves.
        let title = status.map_or("", |status| status.title.as_deref().unwrap_or("Bcode"));
        format!(
            "\x1b]2;{}\x07\x1b]633;bmux;{};agent;{state};{};{}\x07",
            plain(title),
            self.marker,
            encode(AGENT),
            encode(&message),
        )
        .into_bytes()
    }
}

fn encode(text: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(text)
}

/// `text` on one line, bounded and without control characters. BMUX drops a report whose
/// message has any, and in a title they could end the sequence.
fn plain(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .take(MAX_TEXT_CHARS)
        .collect::<String>()
        .trim()
        .to_owned()
}

#[cfg(test)]
#[path = "report_tests.rs"]
mod tests;
