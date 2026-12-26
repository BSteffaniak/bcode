//! Inline pages in messages: fenced code blocks whose info string starts with `page`.
//!
//! ```` ```page id=summary title="Release summary" ```` opens an inline page. Only fences at
//! the top level of the message (not inside lists, quotes or footnotes) are pages once their
//! closing fence has arrived ([`page_fences`]); a trailing fence still being written is found
//! by [`open_page_fence`]. Anything else stays ordinary Markdown. A plain ```` ```html ````
//! block is always a code sample.

use std::ops::Range;

use bcode_page_models::{INLINE_PAGE_ID_PREFIX, PAGE_FENCE_INFO, PageId};
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

/// One complete top-level `page` fence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageFence {
    /// Byte range of the whole fenced block (opening fence through closing fence line).
    pub range: Range<usize>,
    /// Page identity: the fence's `id=` when it is a valid page id, else a content-derived
    /// inline identity.
    pub page_id: PageId,
    /// Whether the identity came from the fence (`id=`).
    pub explicit_id: bool,
    /// `title=` of the fence, if any.
    pub title: Option<String>,
    /// Fence body (raw HTML).
    pub html: String,
}

/// The trailing top-level `page` fence of a message whose closing fence has not arrived yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenPageFence {
    /// Byte range from the opening fence to the end of the message.
    pub range: Range<usize>,
    /// Ordinal of the fence among the message's top-level `page` fences (closed ones first).
    pub ordinal: usize,
    /// `id=` of the fence, when it is a valid page id.
    pub page_id: Option<PageId>,
    /// `title=` of the fence, if any.
    pub title: Option<String>,
    /// The body written so far (raw, unsanitized HTML).
    pub html: String,
}

/// Fence attributes the info string names: `id=` (when valid) and `title=`.
fn fence_attributes(info: &str) -> (Option<PageId>, Option<String>) {
    let mut page_id = None;
    let mut title = None;
    for (key, value) in info_attributes(info) {
        match key.as_str() {
            "id" => page_id = PageId::new(value).ok(),
            "title" if !value.is_empty() => title = Some(value),
            _ => {}
        }
    }
    (page_id, title)
}

/// Parse `key=value` / `key="quoted value"` attributes after the info word.
fn info_attributes(rest: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut chars = rest.trim().char_indices().peekable();
    let text = rest.trim();
    while let Some(&(start, c)) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        let mut key_end = start;
        while let Some(&(index, c)) = chars.peek() {
            if c == '=' || c.is_whitespace() {
                break;
            }
            key_end = index + c.len_utf8();
            chars.next();
        }
        let key = text[start..key_end].to_owned();
        if chars.peek().map(|&(_, c)| c) != Some('=') {
            out.push((key, String::new()));
            continue;
        }
        chars.next();
        let mut value = String::new();
        if let Some(&(_, quote)) = chars.peek()
            && (quote == '"' || quote == '\'')
        {
            chars.next();
            for (_, c) in chars.by_ref() {
                if c == quote {
                    break;
                }
                value.push(c);
            }
        } else {
            while let Some(&(_, c)) = chars.peek() {
                if c.is_whitespace() {
                    break;
                }
                value.push(c);
                chars.next();
            }
        }
        out.push((key, value));
    }
    out
}

/// Content-derived identity of an inline page without `id=`.
#[must_use]
pub fn inline_page_id(html: &str) -> PageId {
    let digest = crate::sha256_hex(html.as_bytes());
    PageId::new(format!("{INLINE_PAGE_ID_PREFIX}{}", &digest[..12]))
        .unwrap_or_else(|_| unreachable!("hex digests are valid page ids"))
}

/// Whether `block` (the source of a fenced code block) ends with a closing fence.
fn closed(block: &str) -> bool {
    let opening = block.trim_start_matches(' ');
    let fence_char = opening.chars().next().unwrap_or('`');
    let fence_len = opening.chars().take_while(|&c| c == fence_char).count();
    let mut lines = block.trim_end_matches(['\n', '\r']).lines();
    if lines.next().is_none() {
        return false;
    }
    lines.next_back().is_some_and(|last| {
        let last = last.trim();
        last.len() >= fence_len && last.chars().all(|c| c == fence_char)
    })
}

/// Complete top-level `page` fences of a Markdown message, in order.
#[must_use]
pub fn page_fences(markdown: &str) -> Vec<PageFence> {
    if !markdown.contains(PAGE_FENCE_INFO) {
        return Vec::new();
    }
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS;
    let mut depth = 0usize;
    let mut current: Option<(Range<usize>, String, String)> = None;
    let mut fences = Vec::new();
    for (event, range) in Parser::new_ext(markdown, options).into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) => {
                let mut words = info.splitn(2, char::is_whitespace);
                let first = words.next().unwrap_or("");
                if depth == 0 && first == PAGE_FENCE_INFO {
                    current = Some((range, words.next().unwrap_or("").to_owned(), String::new()));
                }
                depth += 1;
            }
            Event::Text(text) => {
                if let Some((_, _, body)) = current.as_mut() {
                    body.push_str(&text);
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                depth = depth.saturating_sub(1);
                if let Some((range, info, html)) = current.take()
                    && closed(&markdown[range.clone()])
                {
                    let (page_id, title) = fence_attributes(&info);
                    let explicit_id = page_id.is_some();
                    fences.push(PageFence {
                        range,
                        page_id: page_id.unwrap_or_else(|| inline_page_id(&html)),
                        explicit_id,
                        title,
                        html,
                    });
                }
            }
            Event::Start(_) => depth += 1,
            Event::End(_) => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    fences
}

/// The trailing top-level `page` fence still being written, once its info line is complete.
///
/// `None` when the message has no such fence: every top-level `page` fence is closed, the
/// trailing code block is not a `page` fence, or its info line has no newline yet. A fence
/// nested in a list, quote or footnote is never a page.
#[must_use]
pub fn open_page_fence(markdown: &str) -> Option<OpenPageFence> {
    if !markdown.contains(PAGE_FENCE_INFO) {
        return None;
    }
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS;
    let mut depth = 0usize;
    let mut ordinal = 0usize;
    let mut current: Option<(Range<usize>, String, String)> = None;
    let mut open = None;
    for (event, range) in Parser::new_ext(markdown, options).into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) => {
                let mut words = info.splitn(2, char::is_whitespace);
                if depth == 0 && words.next().unwrap_or("") == PAGE_FENCE_INFO {
                    current = Some((range, words.next().unwrap_or("").to_owned(), String::new()));
                }
                depth += 1;
            }
            Event::Text(text) => {
                if let Some((_, _, body)) = current.as_mut() {
                    body.push_str(&text);
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                depth = depth.saturating_sub(1);
                if let Some((range, info, html)) = current.take() {
                    let block = &markdown[range.start..];
                    if closed(&markdown[range.clone()]) {
                        ordinal += 1;
                    } else if markdown[range.end..].trim().is_empty() && block.contains('\n') {
                        let (page_id, title) = fence_attributes(&info);
                        open = Some(OpenPageFence {
                            range: range.start..markdown.len(),
                            ordinal,
                            page_id,
                            title,
                            html,
                        });
                    }
                }
            }
            Event::Start(_) => depth += 1,
            Event::End(_) => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    open
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_trailing_unclosed_page_fence_is_open() {
        let md =
            "Intro\n\n```page id=done\n<p>a</p>\n```\n\n```page id=live title=\"Live\"\n<h1>Gro";
        let open = open_page_fence(md).expect("open fence");
        assert_eq!(open.ordinal, 1);
        assert_eq!(open.page_id.as_ref().map(PageId::as_str), Some("live"));
        assert_eq!(open.title.as_deref(), Some("Live"));
        assert_eq!(open.html, "<h1>Gro");
        assert_eq!(open.range.end, md.len());
        assert!(md[open.range].starts_with("```page id=live"));
    }

    #[test]
    fn open_fences_need_a_complete_info_line_and_the_top_level() {
        assert_eq!(open_page_fence("```page id=par"), None);
        assert!(open_page_fence("```page id=x\n").is_some());
        assert_eq!(open_page_fence("```page\n<p>x</p>\n```\n"), None);
        assert_eq!(open_page_fence("- item\n\n  ```page\n  <p>nested"), None);
        assert_eq!(open_page_fence("```html\n<p>sample"), None);
    }

    #[test]
    fn top_level_closed_page_fences_are_found() {
        let md = "Intro\n\n```page id=report title=\"Q3 report\"\n<h1>Hi</h1>\n```\n\n\
                  ```html\n<p>sample</p>\n```\n\n- item\n\n  ```page\n  <p>nested</p>\n  ```\n\n\
                  ```page\n<p>anon</p>\n```\n";
        let fences = page_fences(md);
        assert_eq!(fences.len(), 2);
        assert_eq!(fences[0].page_id.as_str(), "report");
        assert!(fences[0].explicit_id);
        assert_eq!(fences[0].title.as_deref(), Some("Q3 report"));
        assert_eq!(fences[0].html, "<h1>Hi</h1>\n");
        assert!(md[fences[0].range.clone()].starts_with("```page"));
        assert!(md[fences[0].range.clone()].trim_end().ends_with("```"));
        assert!(
            fences[1]
                .page_id
                .as_str()
                .starts_with(INLINE_PAGE_ID_PREFIX)
        );
        assert!(!fences[1].explicit_id);
        assert_eq!(fences[1].page_id, inline_page_id("<p>anon</p>\n"));
    }

    #[test]
    fn unclosed_fences_stay_markdown() {
        assert_eq!(page_fences("```page\n<p>streaming").len(), 0);
        assert_eq!(page_fences("~~~~page\n<p>x</p>\n~~~\n").len(), 0);
        assert_eq!(page_fences("~~~page\n<p>x</p>\n~~~~\n").len(), 1);
    }

    #[test]
    fn invalid_ids_fall_back_to_content_identity() {
        let fences = page_fences("```page id=../etc\n<p>x</p>\n```\n");
        assert_eq!(fences.len(), 1);
        assert!(!fences[0].explicit_id);
    }
}
