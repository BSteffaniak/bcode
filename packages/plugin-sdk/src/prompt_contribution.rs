//! Optional system-prompt sections contributed by plugins.
//!
//! When a model turn's system prompt is built, the host asks every plugin that provides
//! `prompt-contribution/v1` ([`contract`], declared in `bpdl/prompt-contribution.bpdl`) for
//! sections to add. Only loaded, enabled plugins provide services, so a
//! disabled plugin contributes nothing. A plugin may also decline by returning no sections, for
//! example when its configuration turns the behavior off or the tool its guidance names is not
//! among [`PromptContributionRequest::offered_tools`].
//!
//! The request says who reads the replies ([`PromptAudience`]): a delegated child's replies go
//! to its parent agent, so presentation guidance meant for people should be left out. It also
//! names the managed harness running the session, if any: harness sessions receive the sections
//! as supplementary instructions next to the harness's own system prompt.
//!
//! Sections are instructions to the model, so they should be short and should name only tools
//! the request says are offered. The host adds them to the stable part of the system prompt
//! in plugin-id order; a contributor should answer the same request the same way so provider
//! prompt caches stay valid.
//!
//! # Compatibility
//!
//! * The interface identifier carries the contract version. Additive changes keep it.
//! * Contributors tolerate unrecognized request fields and the host ignores unrecognized
//!   response fields (the generated records are lenient). A request a contributor cannot read
//!   (an audience it does not know, say) contributes nothing ([`respond`]).
//! * The host drops a section that exceeds a bound rather than truncating it, and drops a
//!   contributor's whole response when it fails, times out, or returns more than
//!   [`MAX_SECTIONS`] sections. A turn never fails because of a contributor.

/// The prompt-contribution contract generated from `bpdl/prompt-contribution.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/prompt_contribution.rs"));
}

/// Interface identity, operation and endpoint of `prompt-contribution/v1`.
pub use bpdl::prompt_contribution as contract;
pub use bpdl::prompt_contribution::{
    PromptAudience, PromptContributionRequest, PromptContributionResponse, PromptSection,
};

use crate::{ServiceRequest, ServiceResponse};

/// Most sections one contributor may return.
pub const MAX_SECTIONS: usize = 4;
/// Maximum byte length of a section heading.
pub const MAX_HEADING_BYTES: usize = 80;
/// Maximum byte length of a section's text.
pub const MAX_SECTION_BYTES: usize = 2 * 1024;
/// Maximum byte length of all contributed sections together.
pub const MAX_TOTAL_BYTES: usize = 8 * 1024;

impl PromptAudience {
    /// Whether replies are read by a person.
    #[must_use]
    pub const fn is_user(&self) -> bool {
        matches!(self, Self::User)
    }
}

impl PromptContributionRequest {
    /// Whether `tool` is offered to the model this turn.
    #[must_use]
    pub fn offers(&self, tool: &str) -> bool {
        self.offered_tools.iter().any(|offered| offered == tool)
    }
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

/// Answer one `prompt-contribution/v1` call with the sections `sections` composes.
///
/// The answer is the generated client's checked frame. A request this SDK cannot read, or
/// another operation, contributes nothing.
#[must_use]
pub fn respond(
    request: &ServiceRequest,
    sections: impl FnOnce(&PromptContributionRequest) -> Vec<PromptSection>,
) -> ServiceResponse {
    use contract::client::ContributeEndpoint;
    let sections = if request.operation == contract::OP_CONTRIBUTE.as_str() {
        crate::decode_endpoint_request::<ContributeEndpoint>(request)
            .map(|call| sections(&call.request))
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    crate::endpoint_response::<ContributeEndpoint>(&PromptContributionResponse { sections })
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_HEADING_BYTES, MAX_SECTION_BYTES, PromptAudience, PromptContributionRequest,
        PromptContributionResponse, PromptSection, ServiceRequest, contract, respond,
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

    #[test]
    fn audience_and_harness_default() {
        let old: PromptContributionRequest =
            serde_json::from_value(serde_json::json!({"session_id": "s"})).unwrap();
        assert_eq!(old.audience, PromptAudience::User);
        assert_eq!(old.harness_instance, None);
        let child: PromptContributionRequest = serde_json::from_value(serde_json::json!({
            "session_id": "s", "audience": "parent_agent", "harness_instance": "claude-code"
        }))
        .unwrap();
        assert_eq!(child.audience, PromptAudience::ParentAgent);
        assert_eq!(child.harness_instance.as_deref(), Some("claude-code"));
    }

    #[test]
    fn unreadable_requests_contribute_nothing() {
        use contract::client::{ContributeEndpoint, ContributeRequest};
        let section = || vec![PromptSection::new("Heading", "Text.")];
        let mut request = crate::endpoint_request::<ContributeEndpoint>(&ContributeRequest {
            request: PromptContributionRequest {
                session_id: "s".into(),
                ..Default::default()
            },
        })
        .unwrap();
        let answer = |request: &ServiceRequest| {
            crate::decode_endpoint_response::<ContributeEndpoint>(&respond(request, |_| section()))
                .unwrap()
                .sections
        };
        assert_eq!(answer(&request), section());
        // A request this SDK cannot read contributes nothing.
        request.payload = b"not a request frame".to_vec();
        assert_eq!(answer(&request), Vec::new());
        // Nor does an audience it does not know.
        assert!(
            serde_json::from_value::<PromptContributionRequest>(serde_json::json!({
                "session_id": "s", "audience": "something_new"
            }))
            .is_err()
        );
    }
}
