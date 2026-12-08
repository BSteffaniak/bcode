//! Inline pages in messages: fenced code blocks whose info string starts with `page`.
//!
//! ```` ```page id=summary title="Release summary" ```` opens an inline page. Only fences at
//! the top level of the message (not inside lists, quotes or footnotes) are pages, and only
//! once their closing fence has arrived; anything else stays ordinary Markdown. A plain
//! ```` ```html ```` block is always a code sample.

use std::ops::Range;

use bcode_page_models::{INLINE_PAGE_ID_PREFIX, PAGE_FENCE_INFO, PageId};
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

/// One complete top-level `page` fence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageFence {
    /// Byte range of the whole fenced block (opening fence through closing fence line).
    pub range: Range<usize>,
    /// Page identity: the fence's `id=`, or a content-derived inline identity.
    pub page_id: PageId,
    /// Whether the identity came from the fence (`id=`).
    pub explicit_id: bool,
    /// `title=` of the fence, if any.
    pub title: Option<String>,
    /// Fence body (raw HTML).
    pub html: String,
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
                    let mut page_id = None;
                    let mut title = None;
                    for (key, value) in info_attributes(&info) {
                        match key.as_str() {
                            "id" => page_id = PageId::new(value).ok(),
                            "title" if !value.is_empty() => title = Some(value),
                            _ => {}
                        }
                    }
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

#[cfg(test)]
mod tests {
    use super::*;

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
