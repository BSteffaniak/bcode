//! Message segments: the inline pages of a Markdown message.

use bcode_page_models::PagePolicy;
use bcode_session_view_models::pages::MessageSegment;
use bcode_session_view_models::{ChatMessageView, TextFormat};

/// Split a Markdown message into Markdown and page segments, in source order.
///
/// Only complete top-level `page` fences become pages (see [`bcode_page::fence`]); plain text
/// and JSON messages, and messages without pages, are one Markdown segment (or none when the
/// text is empty). Fence pages use `policy`.
#[must_use]
pub fn message_segments(message: &ChatMessageView, policy: &PagePolicy) -> Vec<MessageSegment> {
    if message.format == TextFormat::Markdown {
        markdown_segments(&message.text, policy)
    } else if message.text.is_empty() {
        Vec::new()
    } else {
        vec![MessageSegment::Markdown {
            range: 0..message.text.len(),
        }]
    }
}

/// Split Markdown text into Markdown and page segments, in source order (see
/// [`message_segments`]).
#[must_use]
pub fn markdown_segments(text: &str, policy: &PagePolicy) -> Vec<MessageSegment> {
    let fences = bcode_page::fence::page_fences(text);
    let mut segments = Vec::with_capacity(fences.len() * 2 + 1);
    let mut cursor = 0;
    for fence in fences {
        if fence.range.start > cursor && !text[cursor..fence.range.start].trim().is_empty() {
            segments.push(MessageSegment::Markdown {
                range: cursor..fence.range.start,
            });
        }
        cursor = fence.range.end;
        segments.push(MessageSegment::Page {
            page: Box::new(bcode_page::fence_page_ref(&fence, policy)),
            range: fence.range,
        });
    }
    if cursor < text.len() && (cursor == 0 || !text[cursor..].trim().is_empty()) {
        segments.push(MessageSegment::Markdown {
            range: cursor..text.len(),
        });
    }
    segments
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_split_around_complete_page_fences() {
        let message = ChatMessageView::markdown(
            "Here:\n\n```page id=a\n<p>A</p>\n```\n\nand code:\n\n```html\n<p>x</p>\n```\n",
        );
        let segments = message_segments(&message, &PagePolicy::default());
        assert_eq!(segments.len(), 3);
        let MessageSegment::Page { page, range } = &segments[1] else {
            panic!("page segment expected: {segments:?}");
        };
        assert_eq!(page.page_id.as_str(), "a");
        assert!(message.text[range.clone()].starts_with("```page"));
        assert!(message.text[segments[2].range().clone()].contains("```html"));
        assert_eq!(segments[0].range().start, 0);
    }

    #[test]
    fn plain_and_page_free_messages_are_one_segment() {
        let plain = ChatMessageView::plain("```page\n<p>A</p>\n```\n");
        assert_eq!(
            message_segments(&plain, &PagePolicy::default()),
            [MessageSegment::Markdown {
                range: 0..plain.text.len()
            }]
        );
        let streaming = ChatMessageView::markdown("```page\n<p>A</p>");
        assert!(matches!(
            message_segments(&streaming, &PagePolicy::default())[..],
            [MessageSegment::Markdown { .. }]
        ));
    }
}
