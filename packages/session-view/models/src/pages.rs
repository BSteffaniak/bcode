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
        /// The page it renders.
        page: Box<PageRef>,
    },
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
