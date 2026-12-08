//! Inline pages of assistant messages as renderer-neutral segments.

use std::ops::Range;

pub use bcode_page_models::PageRef;
use serde::{Deserialize, Serialize};

/// One part of a Markdown message body, in source order.
///
/// Renderers present [`Self::Markdown`] parts as ordinary Markdown and adapt [`Self::Page`]
/// parts into their native page presentation (terminal cells, an iframe), falling back to
/// the page's `fallback_text`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MessageSegment {
    /// Markdown source bytes of the message text.
    Markdown {
        /// Byte range in the message text.
        range: Range<usize>,
    },
    /// A complete top-level `page` fence.
    Page {
        /// Byte range of the whole fenced block in the message text.
        range: Range<usize>,
        /// The page it renders: the fence as written, or the version with its fetched
        /// resources.
        page: Box<PageRef>,
        /// The state of the fence's external resources, when it has any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resources: Option<Box<PageResourcesView>>,
    },
}

/// The state of a `page` fence's external resources, projected from
/// `page_resources_resolved` events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageResourcesView {
    /// Page identity.
    pub page_id: String,
    /// SHA-256 (hex) of the fence's sanitized HTML.
    pub source_digest: String,
    /// Canonical sequence of the message that holds the fence.
    pub message_sequence: u64,
    /// Sequence of the event this state comes from (later events replace it).
    pub sequence: u64,
    /// The page with its fetched resources, when a version was stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<Box<PageRef>>,
    /// URLs waiting for the user's approval.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending: Vec<String>,
    /// URLs not fetched, with the reason.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_fetched: Vec<bcode_page_models::PageResourceIssue>,
}

impl PageResourcesView {
    /// Hosts of the waiting URLs, in order, without repeats.
    #[must_use]
    pub fn pending_hosts(&self) -> Vec<String> {
        let mut hosts: Vec<String> = Vec::new();
        for url in &self.pending {
            let host = url
                .split_once("://")
                .map_or(url.as_str(), |(_, rest)| rest)
                .split(['/', '?', '#'])
                .next()
                .unwrap_or_default()
                .to_owned();
            if !host.is_empty() && !hosts.contains(&host) {
                hosts.push(host);
            }
        }
        hosts
    }

    /// The one-line state a page card shows while resources wait for approval
    /// (`Wants 2 external resources (cdn.jsdelivr.net)`), or `None` when nothing waits.
    #[must_use]
    pub fn pending_summary(&self) -> Option<String> {
        if self.pending.is_empty() {
            return None;
        }
        let count = self.pending.len();
        Some(format!(
            "Wants {count} external resource{} ({})",
            if count == 1 { "" } else { "s" },
            self.pending_hosts().join(", ")
        ))
    }
}

/// Key of a fence's resource state in [`crate::SessionViewSnapshot::page_resources`].
#[must_use]
pub fn page_resources_key(page_id: &str, source_digest: &str) -> String {
    format!("{page_id}@{source_digest}")
}

impl MessageSegment {
    /// Byte range of the segment in the message text.
    #[must_use]
    pub const fn range(&self) -> &Range<usize> {
        match self {
            Self::Markdown { range } | Self::Page { range, .. } => range,
        }
    }
}
