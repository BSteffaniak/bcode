//! Review-source provider interface (`review-source/v1`) and stack contracts.
//!
//! Provider plugins (for example the GitHub plugin) list pull requests, detect stacks of
//! pull requests, and fetch a pull request's commits into the local repository. The code review
//! plugin stays provider-neutral: a client asks the provider through this interface and passes
//! what it learned to `sources-resolve` as [`ReviewSourceProviderResolution`] values,
//! which the code review service turns into revision-pinned sources.
//!
//! Every type here is provider-neutral: no forge-specific identifiers or fields.

use crate::{
    ResolvedReviewStack, ReviewStack, ReviewStackAttributionResponse, ReviewStackLayer,
    ReviewStackLineAttribution,
};
use serde::{Deserialize, Serialize};

/// Error code: the repository is not served by this provider (for example another host).
pub const REVIEW_SOURCE_ERROR_UNSUPPORTED_REPOSITORY: &str = "unsupported_repository";
/// Error code: the provider has no credentials for the repository.
pub const REVIEW_SOURCE_ERROR_UNAUTHENTICATED: &str = "unauthenticated";
/// Error code: the requested pull request is not open in the repository.
pub const REVIEW_SOURCE_ERROR_PULL_NOT_FOUND: &str = "pull_not_found";
/// Error code: the requested pull request exists but was closed or merged.
///
/// Its message says which. A stack layer closed by a restack reports this, not
/// [`REVIEW_SOURCE_ERROR_PULL_NOT_FOUND`].
pub const REVIEW_SOURCE_ERROR_PULL_CLOSED: &str = "pull_closed";
/// Error code: fetching the pull request's commits failed.
pub const REVIEW_SOURCE_ERROR_FETCH_FAILED: &str = "fetch_failed";
/// Error code: the provider failed in a way that no other code names.
pub const REVIEW_SOURCE_ERROR_FAILED: &str = "provider_failed";
/// Error code: the caller stopped wanting the answer (the review was closed) before it was done.
pub const REVIEW_SOURCE_ERROR_CANCELLED: &str = "cancelled";
/// Diagnostic code: the provider failed while the client gathered a source's resolution.
pub const REVIEW_DIAGNOSTIC_PROVIDER_FAILED: &str = "provider_failed";
/// Diagnostic code: the source's pull request was closed, merged, or no longer exists.
///
/// The provider answered [`REVIEW_SOURCE_ERROR_PULL_CLOSED`] or
/// [`REVIEW_SOURCE_ERROR_PULL_NOT_FOUND`]. For a stack layer, the stack changed since the review
/// was saved.
pub const REVIEW_DIAGNOSTIC_PULL_GONE: &str = "pull_gone";

/// Layer limit of a stack when the configuration sets none.
pub const DEFAULT_REVIEW_STACK_MAX_LAYERS: usize = 64;

/// What happens when a stack has more layers than [`ReviewStackLimit::max_layers`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StackOverLimit {
    /// Resolve every layer and warn; the warning can be dismissed.
    #[default]
    Warn,
    /// Cut the chain at the limit (at the trunk end below the requested pull request, at the
    /// top above it), with a warning in the stack.
    Stop,
}

/// How often a review warns that its stack is over the limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StackLimitReminder {
    /// Until the warning is dismissed once; the review remembers it.
    #[default]
    Once,
    /// Every time the review opens.
    EveryOpen,
}

/// How many layers a resolved stack may have, and what happens beyond that
/// (`[plugins.config."bcode.code_review".stack]`: `max_layers`, `over_limit`, `remind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReviewStackLimit {
    /// Layers beyond which [`Self::over_limit`] applies.
    pub max_layers: usize,
    /// Warn or stop beyond [`Self::max_layers`].
    pub over_limit: StackOverLimit,
    /// How often the review repeats the warning.
    pub remind: StackLimitReminder,
}

impl Default for ReviewStackLimit {
    fn default() -> Self {
        Self {
            max_layers: DEFAULT_REVIEW_STACK_MAX_LAYERS,
            over_limit: StackOverLimit::default(),
            remind: StackLimitReminder::default(),
        }
    }
}

impl ReviewStackLimit {
    /// The limit a provider applies while resolving: the configured one when stopping, none when
    /// only warning.
    #[must_use]
    pub const fn resolve_limit(&self) -> Option<usize> {
        match self.over_limit {
            StackOverLimit::Stop => Some(self.max_layers),
            StackOverLimit::Warn => None,
        }
    }

    /// Whether a stack of `layers` layers deserves the over-limit warning.
    #[must_use]
    pub const fn warns_for(&self, layers: usize) -> bool {
        matches!(self.over_limit, StackOverLimit::Warn) && layers > self.max_layers
    }
}

impl ReviewStack {
    /// Return the layer for pull request `number`.
    #[must_use]
    pub fn layer(&self, number: u64) -> Option<&ReviewStackLayer> {
        self.layers.iter().find(|layer| layer.pull.number == number)
    }

    /// Return the layers from the trunk up to and including pull request `number`.
    #[must_use]
    pub fn layers_through(&self, number: u64) -> Option<&[ReviewStackLayer]> {
        let position = self
            .layers
            .iter()
            .position(|layer| layer.pull.number == number)?;
        Some(&self.layers[..=position])
    }
}

impl ResolvedReviewStack {
    /// Head commit of the top layer, when the stack has layers.
    #[must_use]
    pub fn top_oid(&self) -> Option<&str> {
        self.layers.last().map(|layer| layer.head_oid.as_str())
    }
}

impl ReviewStackAttributionResponse {
    /// Layer that introduced new-side line `line` and the line's number in that layer's head,
    /// if any (the number is `None` when the service did not report it).
    #[must_use]
    pub fn new_line_origin(&self, line: u32) -> Option<(u64, Option<u32>)> {
        find_range(&self.new_ranges, line).map(|range| (range.layer, range.layer_line_of(line)))
    }

    /// Layer that removed old-side line `line` and the line's number in the head of the layer
    /// below it, if any.
    #[must_use]
    pub fn old_line_origin(&self, line: u32) -> Option<(u64, Option<u32>)> {
        find_range(&self.old_ranges, line).map(|range| (range.layer, range.layer_line_of(line)))
    }

    /// Layer that introduced new-side line `line`, if any.
    #[must_use]
    pub fn new_line_layer(&self, line: u32) -> Option<u64> {
        find_layer(&self.new_ranges, line)
    }

    /// Layer that removed old-side line `line`, if any.
    #[must_use]
    pub fn old_line_layer(&self, line: u32) -> Option<u64> {
        find_layer(&self.old_ranges, line)
    }
}

fn find_layer(ranges: &[ReviewStackLineAttribution], line: u32) -> Option<u64> {
    find_range(ranges, line).map(|range| range.layer)
}

fn find_range(
    ranges: &[ReviewStackLineAttribution],
    line: u32,
) -> Option<&ReviewStackLineAttribution> {
    let index = ranges.partition_point(|range| range.end < line);
    ranges.get(index).filter(|range| range.start <= line)
}

impl ReviewStackLineAttribution {
    /// The number of `line` (inside this range) in the layer's own diff.
    #[must_use]
    pub fn layer_line_of(&self, line: u32) -> Option<u32> {
        let offset = line.checked_sub(self.start)?;
        (line <= self.end)
            .then_some(self.layer_line?)
            .and_then(|start| start.checked_add(offset))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ReviewSourceProviderOutcome;
    use crate::{PullRequestSummary, ReviewSourceCapabilities, ReviewSourceProviderManifest};

    fn pull(number: u64) -> PullRequestSummary {
        PullRequestSummary {
            number,
            title: format!("#{number}"),
            author: None,
            base_branch: "main".into(),
            head_branch: format!("b{number}"),
            head_oid: String::new(),
            base_oid: None,
            review_requested_from_me: false,
            draft: false,
            updated: None,
            url: None,
        }
    }

    #[test]
    fn stacks_select_layers_through_a_pull_request() {
        let stack = ReviewStack {
            trunk: "main".into(),
            rooted_at_default_branch: true,
            layers: [1, 2, 3]
                .into_iter()
                .map(|number| ReviewStackLayer {
                    pull: pull(number),
                    parent: (number > 1).then(|| number - 1),
                })
                .collect(),
            requested: 2,
            siblings: Vec::new(),
            warnings: Vec::new(),
        };
        let numbers = |layers: &[ReviewStackLayer]| {
            layers
                .iter()
                .map(|layer| layer.pull.number)
                .collect::<Vec<_>>()
        };
        assert_eq!(numbers(stack.layers_through(2).unwrap()), vec![1, 2]);
        assert!(stack.layers_through(9).is_none());
        assert_eq!(stack.layer(3).unwrap().parent, Some(2));
    }

    #[test]
    fn attribution_looks_up_lines_by_range() {
        let range = |start, end, layer| ReviewStackLineAttribution {
            start,
            end,
            layer,
            layer_line: None,
        };
        let response = ReviewStackAttributionResponse {
            path: "a".into(),
            new_ranges: vec![range(1, 3, 10), range(7, 7, 11)],
            old_ranges: vec![range(4, 5, 11)],
            binary: false,
        };
        assert_eq!(response.new_line_layer(1), Some(10));
        assert_eq!(response.new_line_layer(3), Some(10));
        assert_eq!(response.new_line_layer(4), None);
        assert_eq!(response.new_line_layer(7), Some(11));
        assert_eq!(response.new_line_layer(8), None);
        assert_eq!(response.old_line_layer(5), Some(11));
        assert_eq!(response.old_line_layer(6), None);
    }

    #[test]
    fn provider_outcomes_round_trip_with_kind_tags() {
        let outcome = ReviewSourceProviderOutcome::Failed {
            code: REVIEW_SOURCE_ERROR_UNAUTHENTICATED.into(),
            message: "no token".into(),
        };
        let json = serde_json::to_string(&outcome).unwrap();
        assert!(json.contains(r#""kind":"failed""#), "{json}");
        assert_eq!(
            serde_json::from_str::<ReviewSourceProviderOutcome>(&json).unwrap(),
            outcome
        );
        let manifest: ReviewSourceProviderManifest =
            serde_json::from_str(r#"{"id":"p","label":"P"}"#).unwrap();
        assert_eq!(manifest.capabilities, ReviewSourceCapabilities::default());
        let list: crate::ReviewSourcePullsListResponse =
            serde_json::from_str(r#"{"repository":"o/r","pulls":[]}"#).unwrap();
        assert!(!list.truncated);
    }
}
