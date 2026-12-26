//! Diagram blocks of a document: Mermaid sources in `<pre class="mermaid">` (or `<div
//! class="mermaid">`, Mermaid's own convention), found and replaced with what a renderer drew.
//!
//! Renderers draw the sources off the draw path (the page engine draws them natively with
//! `bmux_mermaid`) and [`replace`] swaps each block for a `<figure class="bc-diagram">` holding
//! the SVG or the box-drawing text grid, or keeps the source with a caption saying why it
//! could not be drawn. Markdown fences are split out ([`markdown_fences`]) and turned into
//! blocks ([`block_html`]) first.

use std::cell::RefCell;
use std::fmt::Write as _;

use html5ever::tokenizer::Tag;

use crate::html::{Decision, Visitor, attribute, rewrite};

/// Elements that hold a diagram source when they have the `mermaid` class.
const HOSTS: [&str; 2] = ["pre", "div"];

/// A diagram block found in a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagramBlock {
    /// The diagram source, as text.
    pub source: String,
    /// Its caption (`data-caption`), if any.
    pub caption: Option<String>,
}

fn is_mermaid(tag: &Tag) -> bool {
    HOSTS.contains(&&*tag.name)
        && attribute(tag, "class").is_some_and(|class| {
            class
                .split_ascii_whitespace()
                .any(|word| word.eq_ignore_ascii_case("mermaid"))
        })
}

struct Finder {
    blocks: Vec<DiagramBlock>,
    /// The open block's element name and nesting depth of that name.
    open: Option<(String, usize)>,
}

impl Visitor for Finder {
    fn start_tag(&mut self, tag: &mut Tag) -> Decision {
        if let Some((name, depth)) = self.open.as_mut() {
            if &*tag.name == name.as_str() && !tag.self_closing {
                *depth += 1;
            }
            return Decision::Keep;
        }
        if is_mermaid(tag) && !tag.self_closing {
            self.open = Some((tag.name.to_string(), 1));
            self.blocks.push(DiagramBlock {
                source: String::new(),
                caption: attribute(tag, "data-caption").map(str::to_owned),
            });
        }
        Decision::Keep
    }

    fn text(&mut self, element: Option<&str>, text: &str) -> Option<String> {
        if element.is_none()
            && self.open.is_some()
            && let Some(block) = self.blocks.last_mut()
        {
            block.source.push_str(text);
        }
        None
    }

    fn end_tag(&mut self, name: &str) -> Option<String> {
        if let Some((open, depth)) = self.open.as_mut()
            && open == name
        {
            *depth -= 1;
            if *depth == 0 {
                self.open = None;
            }
        }
        None
    }
}

/// The diagram blocks of `html`, in document order.
#[must_use]
pub fn find(html: &str) -> Vec<DiagramBlock> {
    if !html.to_ascii_lowercase().contains("mermaid") {
        return Vec::new();
    }
    let mut finder = Finder {
        blocks: Vec::new(),
        open: None,
    };
    let _ = rewrite(html, &mut finder);
    for block in &mut finder.blocks {
        block.source = block.source.trim_matches('\n').to_owned();
    }
    finder.blocks
}

struct ThemeReader(Option<String>);

impl Visitor for ThemeReader {
    fn start_tag(&mut self, tag: &mut Tag) -> Decision {
        if self.0.is_none()
            && &*tag.name == "meta"
            && attribute(tag, "name") == Some(crate::style::DIAGRAM_THEME_META)
        {
            self.0 = attribute(tag, "content").map(str::to_owned);
        }
        Decision::Keep
    }
}

/// The diagram theme a document carries ([`crate::style::apply`]): Mermaid configuration as
/// JSON.
#[must_use]
pub fn theme(html: &str) -> Option<String> {
    if !html.contains(crate::style::DIAGRAM_THEME_META) {
        return None;
    }
    let mut reader = ThemeReader(None);
    let _ = rewrite(html, &mut reader);
    reader.0
}

/// What became of one diagram block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Drawn {
    /// Drawn: the SVG markup.
    Svg(String),
    /// Drawn as a terminal cell grid: the content of a `<pre>` (escaped text in styled
    /// `<span>`s, one line per row).
    Cells(String),
    /// Not drawn, and why.
    Failed(String),
}

struct Replacer<'d> {
    drawn: &'d [Drawn],
    blocks: &'d [DiagramBlock],
    next: RefCell<usize>,
}

impl Visitor for Replacer<'_> {
    fn start_tag(&mut self, tag: &mut Tag) -> Decision {
        if !is_mermaid(tag) || tag.self_closing {
            return Decision::Keep;
        }
        let index = {
            let mut next = self.next.borrow_mut();
            let index = *next;
            *next += 1;
            index
        };
        let (Some(drawn), Some(block)) = (self.drawn.get(index), self.blocks.get(index)) else {
            return Decision::Keep;
        };
        let caption = block
            .caption
            .as_deref()
            .map(|caption| format!("<figcaption>{}</figcaption>", escape(caption)))
            .unwrap_or_default();
        Decision::Replace(match drawn {
            Drawn::Svg(svg) => {
                format!("<figure class=\"bc-diagram\" role=\"img\">{svg}{caption}</figure>")
            }
            Drawn::Cells(cells) => format!(
                "<figure class=\"bc-diagram bc-diagram-cells\" role=\"img\">\
                 <pre class=\"bc-diagram-grid\">{cells}</pre>{caption}</figure>"
            ),
            Drawn::Failed(reason) => {
                let mut out = format!(
                    "<figure class=\"bc-diagram bc-diagram-failed\"><pre class=\"bc-diagram-source\">{}</pre>",
                    escape(&block.source)
                );
                let _ = write!(
                    out,
                    "<figcaption>The diagram could not be drawn: {}</figcaption>{caption}</figure>",
                    escape(reason)
                );
                out
            }
        })
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// `html` with its diagram blocks ([`find`], same order) replaced by `drawn`.
#[must_use]
pub fn replace(html: &str, drawn: &[Drawn]) -> String {
    let blocks = find(html);
    if blocks.is_empty() {
        return html.to_owned();
    }
    rewrite(
        html,
        &mut Replacer {
            drawn,
            blocks: &blocks,
            next: RefCell::new(0),
        },
    )
}

struct Placeholders<'b> {
    blocks: &'b [DiagramBlock],
    next: usize,
}

impl Visitor for Placeholders<'_> {
    fn start_tag(&mut self, tag: &mut Tag) -> Decision {
        if !is_mermaid(tag) || tag.self_closing {
            return Decision::Keep;
        }
        let rows = self
            .blocks
            .get(self.next)
            .map_or(PLACEHOLDER_MIN_ROWS, |block| {
                block
                    .source
                    .lines()
                    .count()
                    .clamp(PLACEHOLDER_MIN_ROWS, PLACEHOLDER_MAX_ROWS)
            });
        self.next += 1;
        Decision::Replace(format!(
            "<figure class=\"bc-diagram bc-diagram-pending\" style=\"height:{rows}em;\
             border:1px dashed;margin:0\"><figcaption>Diagram…</figcaption></figure>"
        ))
    }
}

/// Fewest rows a diagram placeholder takes.
const PLACEHOLDER_MIN_ROWS: usize = 3;
/// Most rows a diagram placeholder takes.
const PLACEHOLDER_MAX_ROWS: usize = 16;

/// `html` with each diagram block ([`find`]) replaced by a placeholder box sized by its
/// source's line count, for a page still being written: diagrams are drawn only once the
/// page is complete.
#[must_use]
pub fn placeholders(html: &str) -> String {
    let blocks = find(html);
    if blocks.is_empty() {
        return html.to_owned();
    }
    rewrite(
        html,
        &mut Placeholders {
            blocks: &blocks,
            next: 0,
        },
    )
}

/// One run of a markdown body: markdown, or a ```` ```mermaid ```` fence's source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkdownRun {
    /// Markdown.
    Markdown(String),
    /// A Mermaid fence's source.
    Mermaid(String),
}

/// `markdown` split at its ```` ```mermaid ```` (or `~~~mermaid`) fences, in order. Text with no
/// fence is one markdown run. Markdown runs of only whitespace are left out.
///
/// Other code fences are not tracked, so a Mermaid fence quoted inside one is split out too.
#[must_use]
pub fn markdown_fences(markdown: &str) -> Vec<MarkdownRun> {
    let mut runs = Vec::new();
    let mut text = String::new();
    let mut fence: Option<(String, String)> = None;
    for line in markdown.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        if let Some((opening, source)) = fence.as_mut() {
            let close = trimmed.trim_end();
            let fence_char = opening.chars().next().unwrap_or('`');
            let fence_len = opening.chars().take_while(|ch| *ch == fence_char).count();
            if indent < 4
                && close.chars().count() >= fence_len
                && close.chars().all(|ch| ch == fence_char)
            {
                if !text.trim().is_empty() {
                    runs.push(MarkdownRun::Markdown(std::mem::take(&mut text)));
                }
                text.clear();
                runs.push(MarkdownRun::Mermaid(
                    source.trim_end_matches('\n').to_owned(),
                ));
                fence = None;
            } else {
                source.push_str(line);
            }
            continue;
        }
        if indent < 4 {
            let marker: String = trimmed
                .chars()
                .take_while(|ch| *ch == '`' || *ch == '~')
                .collect();
            let uniform = marker.chars().all(|ch| marker.starts_with(ch));
            if marker.len() >= 3
                && uniform
                && trimmed[marker.len()..]
                    .trim()
                    .split_ascii_whitespace()
                    .next()
                    .is_some_and(|info| info.eq_ignore_ascii_case("mermaid"))
            {
                fence = Some((
                    format!("{marker}{}", &trimmed[marker.len()..]),
                    String::new(),
                ));
                continue;
            }
        }
        text.push_str(line);
    }
    if let Some((opening, source)) = fence {
        // An unclosed fence stays markdown, as a renderer would show it.
        text.push_str(&opening);
        text.push_str(&source);
    }
    if !text.trim().is_empty() {
        runs.push(MarkdownRun::Markdown(text));
    }
    runs
}

/// A Mermaid source as a diagram block.
#[must_use]
pub fn block_html(source: &str) -> String {
    format!("<pre class=\"mermaid\">{}</pre>", escape(source))
}

#[cfg(test)]
mod tests {
    #[test]
    fn placeholders_replace_complete_and_unclosed_diagram_blocks() {
        let html = "<p>a</p><pre class=\"mermaid\">graph TD\nA-->B</pre><p>b</p>\
                    <pre class=\"mermaid\">graph LR\nX-->Y\nY-->Z\nZ-->W\nW-->V";
        let out = super::placeholders(html);
        assert_eq!(out.matches("bc-diagram-pending").count(), 2, "{out}");
        assert!(!out.contains("A-->B") && !out.contains("X-->Y"), "{out}");
        assert!(out.contains("height:5em"), "{out}");
        assert!(out.contains("<p>b</p>"), "{out}");
        assert_eq!(super::placeholders("<p>none</p>"), "<p>none</p>");
    }

    use super::*;

    #[test]
    fn blocks_are_found_with_their_decoded_source_and_replaced_in_order() {
        let html = "<p>x</p><pre class=\"mermaid\" data-caption=\"Flow\">\ngraph TD; A--&gt;B\n</pre>\
                    <div class=\"note mermaid\">sequenceDiagram\nA-&gt;&gt;B: hi</div><pre>plain</pre>";
        let blocks = find(html);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].source, "graph TD; A-->B");
        assert_eq!(blocks[0].caption.as_deref(), Some("Flow"));
        assert_eq!(blocks[1].source, "sequenceDiagram\nA->>B: hi");
        let out = replace(
            html,
            &[
                Drawn::Svg("<svg id=\"d1\"></svg>".to_owned()),
                Drawn::Failed("Parse error".to_owned()),
            ],
        );
        assert!(out.contains("<figure class=\"bc-diagram\" role=\"img\"><svg id=\"d1\"></svg><figcaption>Flow</figcaption></figure>"), "{out}");
        assert!(out.contains("bc-diagram-failed"));
        assert!(out.contains("A-&gt;&gt;B: hi"));
        assert!(out.contains("could not be drawn: Parse error"));
        assert!(out.contains("<pre>plain</pre>"));
    }

    #[test]
    fn cell_drawings_replace_blocks_with_a_preformatted_grid() {
        let out = replace(
            "<pre class=\"mermaid\" data-caption=\"Flow\">graph TD; A--&gt;B</pre>",
            &[Drawn::Cells(
                "<span style=\"color:#fff\">┌─┐</span>".to_owned(),
            )],
        );
        assert_eq!(
            out,
            "<figure class=\"bc-diagram bc-diagram-cells\" role=\"img\"><pre class=\"bc-diagram-grid\">\
             <span style=\"color:#fff\">┌─┐</span></pre><figcaption>Flow</figcaption></figure>"
        );
    }

    #[test]
    fn the_theme_comes_from_the_applied_palette() {
        let palette = crate::style::PagePalette::dark();
        let html = crate::style::apply("<pre class=\"mermaid\">graph TD</pre>", &palette);
        assert_eq!(theme(&html), Some(palette.mermaid_config()));
        assert_eq!(theme("<p>x</p>"), None);
    }

    #[test]
    fn markdown_splits_at_mermaid_fences_only() {
        let runs = markdown_fences(
            "Intro\n\n```mermaid\nflowchart TD\n  A --> B\n```\n\nAfter\n```rust\nfn x() {}\n```\n~~~ mermaid\ngraph LR\n~~~\n",
        );
        assert_eq!(
            runs,
            vec![
                MarkdownRun::Markdown("Intro\n\n".to_owned()),
                MarkdownRun::Mermaid("flowchart TD\n  A --> B".to_owned()),
                MarkdownRun::Markdown("\nAfter\n```rust\nfn x() {}\n```\n".to_owned()),
                MarkdownRun::Mermaid("graph LR".to_owned()),
            ]
        );
        assert_eq!(
            markdown_fences("no fence"),
            vec![MarkdownRun::Markdown("no fence".to_owned())]
        );
        let unclosed = markdown_fences("a\n```mermaid\ngraph TD\n");
        assert_eq!(unclosed.len(), 1);
    }
}
