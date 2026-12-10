//! Message segments: the inline pages of a Markdown message.

use std::collections::BTreeMap;

use bcode_page_models::PagePolicy;
use bcode_session_view_models::pages::{MessageSegment, PageResourcesView, page_resources_key};
use bcode_session_view_models::{ChatMessageView, TextFormat};

pub use bcode_page::fence::{OpenPageFence, open_page_fence};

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
    markdown_segments_with(text, policy, &BTreeMap::new())
}

/// [`markdown_segments`] with the fences' resource states.
///
/// The states are [`bcode_session_view_models::SessionViewSnapshot::page_resources`]: a fence
/// whose resources were fetched shows that version, and every fence with external resources
/// carries its state.
#[must_use]
pub fn markdown_segments_with(
    text: &str,
    policy: &PagePolicy,
    resources: &BTreeMap<String, PageResourcesView>,
) -> Vec<MessageSegment> {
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
        let written = bcode_page::fence_page_ref(&fence, policy);
        let state = resources
            .get(&page_resources_key(
                written.page_id.as_str(),
                &written.html_digest,
            ))
            .cloned();
        let page = state
            .as_ref()
            .and_then(|state| state.page.clone())
            .unwrap_or_else(|| Box::new(written));
        segments.push(MessageSegment::Page {
            page,
            range: fence.range,
            resources: state.map(Box::new),
        });
    }
    if cursor < text.len() && (cursor == 0 || !text[cursor..].trim().is_empty()) {
        segments.push(MessageSegment::Markdown {
            range: cursor..text.len(),
        });
    }
    segments
}

/// [`markdown_segments_with`] for a message that may still be written.
///
/// A trailing top-level `page` fence whose closing fence has not arrived becomes a
/// [`MessageSegment::StreamingPage`] (once its info line is complete), cut off when `complete`.
///
/// The partial page is sanitized like a complete fence (an incomplete trailing tag is dropped,
/// never emitted), and its fallback text is the visible text written so far.
#[must_use]
pub fn markdown_segments_streaming(
    text: &str,
    policy: &PagePolicy,
    resources: &BTreeMap<String, PageResourcesView>,
    complete: bool,
) -> Vec<MessageSegment> {
    let Some(open) = open_page_fence(text) else {
        return markdown_segments_with(text, policy, resources);
    };
    let mut segments = markdown_segments_with(&text[..open.range.start], policy, resources);
    let fence = bcode_page::fence::PageFence {
        range: open.range.clone(),
        explicit_id: open.page_id.is_some(),
        page_id: open
            .page_id
            .clone()
            .unwrap_or_else(|| bcode_page::fence::inline_page_id(&open.html)),
        title: open.title.clone(),
        html: open.html,
    };
    segments.push(MessageSegment::StreamingPage {
        range: open.range,
        ordinal: open.ordinal,
        page: Box::new(bcode_page::fence_page_ref(&fence, policy)),
        cut_off: complete,
    });
    segments
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_trailing_open_fence_streams_and_is_cut_off_when_the_message_completes() {
        let text = "Intro\n\n```page id=a\n<p>A</p>\n```\n\n```page id=b title=\"Live\"\n\
                    <h1>Live</h1><p>Gro<img src=\"javascript:alert(1)";
        let segments =
            markdown_segments_streaming(text, &PagePolicy::default(), &BTreeMap::new(), false);
        assert!(matches!(segments[1], MessageSegment::Page { .. }));
        let MessageSegment::StreamingPage {
            range,
            ordinal,
            page,
            cut_off,
        } = &segments[2]
        else {
            panic!("a streaming page: {segments:?}");
        };
        assert_eq!(*ordinal, 1);
        assert!(!cut_off);
        assert_eq!(range.end, text.len());
        assert_eq!(page.page_id.as_str(), "b");
        assert_eq!(page.title.as_deref(), Some("Live"));
        let html = page.html.as_deref().unwrap_or_default();
        assert!(html.contains("<h1>Live</h1>"), "{html}");
        assert!(!html.contains("javascript"), "{html}");
        assert!(!html.contains("<img"), "{html}");
        assert!(page.fallback_text.contains("Gro"), "{}", page.fallback_text);
        let cut = markdown_segments_streaming(text, &PagePolicy::default(), &BTreeMap::new(), true);
        assert!(matches!(
            cut.last(),
            Some(MessageSegment::StreamingPage { cut_off: true, .. })
        ));
        // Without an open fence the segments are the complete ones.
        let closed = "```page id=a\n<p>A</p>\n```\n";
        assert_eq!(
            markdown_segments_streaming(closed, &PagePolicy::default(), &BTreeMap::new(), false),
            markdown_segments(closed, &PagePolicy::default())
        );
    }

    #[test]
    fn messages_split_around_complete_page_fences() {
        let message = ChatMessageView::markdown(
            "Here:\n\n```page id=a\n<p>A</p>\n```\n\nand code:\n\n```html\n<p>x</p>\n```\n",
        );
        let segments = message_segments(&message, &PagePolicy::default());
        assert_eq!(segments.len(), 3);
        let MessageSegment::Page { page, range, .. } = &segments[1] else {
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

    #[test]
    fn fences_show_their_fetched_version_and_resource_state() {
        let text = "```page id=chart\n<p>chart</p>\n```\n";
        let written = &markdown_segments(text, &PagePolicy::default())[0];
        let MessageSegment::Page {
            page, resources, ..
        } = written
        else {
            panic!("a page segment");
        };
        assert!(resources.is_none());
        let mut fetched = (**page).clone();
        fetched.html = Some("<p>chart with its library</p>".to_owned());
        let state = PageResourcesView {
            page_id: "chart".to_owned(),
            source_digest: page.html_digest.clone(),
            message_sequence: 1,
            sequence: 2,
            page: Some(Box::new(fetched.clone())),
            pending: vec![
                "https://cdn.example/a.js".to_owned(),
                "https://cdn.example/b.js".to_owned(),
            ],
            not_fetched: Vec::new(),
        };
        assert_eq!(
            state.pending_summary().as_deref(),
            Some("Wants 2 external resources (cdn.example)")
        );
        let states = BTreeMap::from([(
            page_resources_key("chart", &page.html_digest),
            state.clone(),
        )]);
        let segments = markdown_segments_with(text, &PagePolicy::default(), &states);
        let MessageSegment::Page {
            page, resources, ..
        } = &segments[0]
        else {
            panic!("a page segment");
        };
        assert_eq!(**page, fetched);
        assert_eq!(resources.as_deref(), Some(&state));
        // Another version of the fence (different content) keeps its own state.
        let changed = markdown_segments_with(
            "```page id=chart\n<p>changed</p>\n```\n",
            &PagePolicy::default(),
            &states,
        );
        assert!(matches!(
            &changed[0],
            MessageSegment::Page {
                resources: None,
                ..
            }
        ));
    }
}
