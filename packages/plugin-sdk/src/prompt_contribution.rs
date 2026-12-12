//! Optional system-prompt sections contributed by plugins.
//!
//! When a model turn's system prompt is built, the host asks every plugin that provides
//! [`INTERFACE_ID`] for sections to add. Only loaded, enabled plugins provide services, so a
//! disabled plugin contributes nothing. A plugin may also decline by returning no sections, for
//! example when its configuration turns the behavior off or the tool its guidance names is not
//! among [`PromptContributionRequest::offered_tools`].
//!
//! Sections are instructions to the model, so they should be short and should name only tools
//! the request says are offered. The host adds them to the stable part of the system prompt
//! in plugin-id order; a contributor should answer the same request the same way so provider
//! prompt caches stay valid.
//!
//! # Compatibility
//!
//! * The interface identifier carries the contract version. Additive changes keep it.
//! * Contributors must tolerate unrecognized request fields; the host ignores unrecognized
//!   response fields.
//! * The host drops a section that exceeds a bound rather than truncating it, and drops a
//!   contributor's whole response when it fails, times out, or returns more than
//!   [`MAX_SECTIONS`] sections. A turn never fails because of a contributor.

use serde::{Deserialize, Serialize};

/// Multi-provider contribution interface. Missing contributors are a no-op.
pub const INTERFACE_ID: &str = "bcode.prompt-contribution/v1";
/// Ask for sections; the request payload is a [`PromptContributionRequest`] and the response
/// a [`PromptContributionResponse`].
pub const OP_CONTRIBUTE: &str = "contribute";
/// Most sections one contributor may return.
pub const MAX_SECTIONS: usize = 4;
/// Maximum byte length of a section heading.
pub const MAX_HEADING_BYTES: usize = 80;
/// Maximum byte length of a section's text.
pub const MAX_SECTION_BYTES: usize = 2 * 1024;
/// Maximum byte length of all contributed sections together.
pub const MAX_TOTAL_BYTES: usize = 8 * 1024;

/// What the host tells a contributor about the turn.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptContributionRequest {
    /// Session the turn belongs to.
    pub session_id: String,
    /// Agent profile of the turn, such as `build` or `plan`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// Exact names of the tools offered to the model this turn, sorted.
    #[serde(default)]
    pub offered_tools: Vec<String>,
    /// Absolute working directory of the session, when the host knows it. A contributor that
    /// describes the workspace, such as its repository's configuration, reads it from here and
    /// declines when it is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_directory: Option<String>,
}

impl PromptContributionRequest {
    /// Whether `tool` is offered to the model this turn.
    #[must_use]
    pub fn offers(&self, tool: &str) -> bool {
        self.offered_tools.iter().any(|offered| offered == tool)
    }
}

/// A contributor's sections, in the order they should appear.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptContributionResponse {
    /// Sections to add; empty to contribute nothing.
    #[serde(default)]
    pub sections: Vec<PromptSection>,
}

/// One titled block of system-prompt text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptSection {
    /// Short single-line heading, at most [`MAX_HEADING_BYTES`].
    pub heading: String,
    /// The instructions, at most [`MAX_SECTION_BYTES`].
    pub text: String,
}

impl PromptSection {
    /// A section with `heading` and `text`.
    #[must_use]
    pub fn new(heading: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            heading: heading.into(),
            text: text.into(),
        }
    }

    /// Whether the section is within its bounds: a non-empty single-line heading and
    /// non-empty text, each within its byte limit.
    #[must_use]
    pub fn is_within_bounds(&self) -> bool {
        let heading = self.heading.trim();
        let text = self.text.trim();
        !heading.is_empty()
            && heading.len() <= MAX_HEADING_BYTES
            && !heading.contains('\n')
            && !text.is_empty()
            && text.len() <= MAX_SECTION_BYTES
    }
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_HEADING_BYTES, MAX_SECTION_BYTES, PromptContributionRequest,
        PromptContributionResponse, PromptSection,
    };

    #[test]
    fn sections_outside_their_bounds_are_recognized() {
        assert!(PromptSection::new("Reporting", "Use the tool.").is_within_bounds());
        assert!(!PromptSection::new("", "text").is_within_bounds());
        assert!(!PromptSection::new("two\nlines", "text").is_within_bounds());
        assert!(!PromptSection::new("h".repeat(MAX_HEADING_BYTES + 1), "t").is_within_bounds());
        assert!(!PromptSection::new("h", "t".repeat(MAX_SECTION_BYTES + 1)).is_within_bounds());
        assert!(!PromptSection::new("h", "  ").is_within_bounds());
    }

    #[test]
    fn unknown_fields_are_tolerated_both_ways() {
        let request: PromptContributionRequest = serde_json::from_value(serde_json::json!({
            "session_id": "s", "offered_tools": ["a.b"], "future": 1
        }))
        .unwrap();
        assert!(request.offers("a.b"));
        assert!(!request.offers("c"));
        let response: PromptContributionResponse =
            serde_json::from_value(serde_json::json!({"sections": [], "future": true})).unwrap();
        assert_eq!(response.sections, Vec::new());
    }
}
