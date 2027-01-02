//! Deterministic, prompt-cache-stable BMUX context contribution for sessions.
//!
//! Contributes one short system-prompt section when BMUX environment context is detected and
//! prompt context is enabled. Outside a BMUX environment, contributes nothing so sessions
//! without BMUX incur zero prompt overhead. Never executes subprocesses and never includes the
//! secret `BMUX_SHELL_MARKER` token.

use std::fmt::Write as _;

use bcode_plugin_sdk::prompt_contribution::{
    MAX_SECTION_BYTES, PromptContributionRequest, PromptSection,
};

use crate::contract::EnvironmentContext;
use crate::tools::BMUX_CONTEXT_TOOL;

/// Heading for the contributed BMUX environment section.
pub const HEADING: &str = "BMUX environment";

/// Most characters kept per environment field rendered in the system prompt.
const MAX_PROMPT_FIELD_CHARS: usize = 120;

/// Build prompt sections for a turn from deterministic BMUX environment facts.
#[must_use]
pub fn prompt_sections(
    request: &PromptContributionRequest,
    environment: &EnvironmentContext,
    enabled: bool,
) -> Vec<PromptSection> {
    if !enabled || !environment.detected {
        return Vec::new();
    }

    let mut lines = Vec::new();
    if environment.in_pane {
        let mut line = "This Bcode process is running inside a BMUX terminal pane".to_owned();
        if let Some(pane_id) = environment.pane_id.as_deref() {
            let _ = write!(line, " (pane {})", bounded(pane_id));
        }
        line.push('.');
        lines.push(line);
    } else {
        lines
            .push("BMUX runtime environment variables are configured for this process.".to_owned());
    }

    let mut details = Vec::new();
    if let Some(runtime_name) = environment.runtime_name.as_deref() {
        details.push(format!("runtime={}", bounded(runtime_name)));
    }
    if let Some(target) = environment.target.as_deref() {
        details.push(format!("target={}", bounded(target)));
    }
    if let Some(slot_name) = environment.slot_name.as_deref() {
        details.push(format!("slot={}", bounded(slot_name)));
    }
    if let Some(nested) = environment.nested_multiplexer.as_deref() {
        details.push(format!("nested_multiplexer={}", bounded(nested)));
    }
    if !details.is_empty() {
        lines.push(format!("Detected context: {}.", details.join(", ")));
    }

    if request.offers(BMUX_CONTEXT_TOOL) {
        lines.push(format!(
            "Use `{BMUX_CONTEXT_TOOL}` when you need live BMUX sessions, tabs, or pane agent statuses."
        ));
    }

    let text = lines.join("\n");
    let section = PromptSection::new(HEADING, truncate_to_bytes(&text, MAX_SECTION_BYTES));
    if section.is_within_bounds() {
        vec![section]
    } else {
        Vec::new()
    }
}

fn bounded(value: &str) -> String {
    let count = value.chars().count();
    if count <= MAX_PROMPT_FIELD_CHARS {
        return value.to_owned();
    }
    let mut out: String = value.chars().take(MAX_PROMPT_FIELD_CHARS).collect();
    out.push('…');
    out
}

fn truncate_to_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].trim_end().to_owned()
}
