//! Token-level HTML rewriting: sanitization, asset inlining, patching by element id and
//! text extraction.
//!
//! Documents are tokenized with html5ever's spec tokenizer (raw-text elements switch the
//! tokenizer state exactly as a browser does) and re-serialized token by token. The output
//! is equivalent markup, not a pretty-printed tree: unknown elements, comments and
//! malformed input survive as the tokenizer saw them.

use std::cell::RefCell;
use std::collections::BTreeMap;

use html5ever::TokenizerResult;
use html5ever::tendril::StrTendril;
use html5ever::tokenizer::states::RawKind;
use html5ever::tokenizer::{
    BufferQueue, Tag, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts,
};

/// Attributes whose value is a URL.
const URL_ATTRIBUTES: &[&str] = &[
    "href",
    "src",
    "action",
    "formaction",
    "xlink:href",
    "poster",
    "cite",
    "background",
    "data",
    "ping",
    "longdesc",
    "manifest",
    "codebase",
    "lowsrc",
    "dynsrc",
    "icon",
];

/// Elements whose content is raw text.
const RAWTEXT: &[&str] = &["style", "xmp", "iframe", "noembed", "noframes"];
/// Elements whose content is escapable raw text.
const RCDATA: &[&str] = &["title", "textarea"];
/// Void elements (no end tag).
const VOID: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source", "track",
    "wbr", "param", "keygen",
];

/// Schemes a navigating attribute (`href`, `action`, ...) may use.
///
/// `page:` and `pr:` link other pages and pull requests from pages attached to a review
/// (`docs/agent-authored-guides.md`); they are inert elsewhere.
const NAVIGATION_SCHEMES: &[&str] = &["http", "https", "mailto", "tel", "bcode", "page", "pr"];
/// Schemes an embedding attribute (`src`, `poster`, ...) may use.
const EMBED_SCHEMES: &[&str] = &["http", "https", "data", "blob"];

/// What sanitization removed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SanitizeReport {
    /// `<base>` elements removed.
    pub base_elements: usize,
    /// `<meta http-equiv=refresh>` elements removed.
    pub refresh_elements: usize,
    /// URL attributes removed for a disallowed scheme, as `element.attribute`.
    pub removed_urls: Vec<String>,
}

impl SanitizeReport {
    /// Whether the report lists no removal. Candidates dropped from a `srcset` that keeps
    /// others are not listed.
    #[must_use]
    pub const fn is_clean(&self) -> bool {
        self.base_elements == 0 && self.refresh_elements == 0 && self.removed_urls.is_empty()
    }
}

/// A URL attribute's classification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UrlKind {
    /// A fragment (`#id`).
    Fragment,
    /// A page-relative path (normalized: no leading `./` or `/`), with its query/fragment.
    Relative {
        /// Normalized path.
        path: String,
        /// `?query#fragment` suffix, if any.
        suffix: String,
    },
    /// An absolute URL with a scheme (lowercase).
    Absolute {
        /// Scheme.
        scheme: String,
    },
    /// A protocol-relative network URL (`//host/...`).
    NetworkPath,
}

/// Classify a URL attribute value as a browser reads it: without leading whitespace and control
/// characters, and without tabs and line breaks anywhere.
#[must_use]
pub fn classify_url(value: &str) -> UrlKind {
    let cleaned: String = value
        .trim_start_matches(|c: char| c.is_whitespace() || c.is_control())
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .collect();
    let trimmed = cleaned.as_str();
    if trimmed.starts_with('#') {
        return UrlKind::Fragment;
    }
    if trimmed.starts_with("//") || trimmed.starts_with("\\\\") {
        return UrlKind::NetworkPath;
    }
    // A colon before any path character ends a scheme. One that is not a valid scheme is still
    // interpreted as one by some parsers, so it counts as an unknown scheme.
    if let Some((scheme, _)) = trimmed.split_once(':')
        && !scheme.contains(['/', '?', '#'])
    {
        return UrlKind::Absolute {
            scheme: scheme.to_ascii_lowercase(),
        };
    }
    let split = trimmed.find(['?', '#']).unwrap_or(trimmed.len());
    let (path, suffix) = trimmed.split_at(split);
    UrlKind::Relative {
        path: normalize_relative(path),
        suffix: suffix.to_owned(),
    }
}

/// Normalize a page-relative path: drop leading `/` and `./`, resolve `..` within the page.
#[must_use]
pub fn normalize_relative(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

fn navigates(element: &str, attribute: &str) -> bool {
    matches!(
        attribute,
        "href" | "action" | "formaction" | "ping" | "cite" | "longdesc" | "manifest"
    ) && !matches!(element, "link")
}

fn allowed(element: &str, attribute: &str, kind: &UrlKind) -> bool {
    match kind {
        UrlKind::Fragment | UrlKind::Relative { .. } | UrlKind::NetworkPath => true,
        UrlKind::Absolute { scheme } => {
            if navigates(element, attribute) {
                NAVIGATION_SCHEMES.contains(&scheme.as_str())
            } else {
                EMBED_SCHEMES.contains(&scheme.as_str())
            }
        }
    }
}

/// Per-start-tag decision of a rewrite.
pub(crate) enum Decision {
    /// Emit the (possibly modified) tag.
    Keep,
    /// Drop the tag only (content stays).
    Drop,
    /// Emit this markup instead of the element and its content.
    Replace(String),
    /// Emit this markup instead of the start tag only (content stays).
    Markup(String),
}

pub(crate) trait Visitor {
    fn start_tag(&mut self, tag: &mut Tag) -> Decision;
    fn text(&mut self, _element: Option<&str>, text: &str) -> Option<String> {
        let _ = text;
        None
    }
    /// Markup to emit instead of the end tag `name` (`None` keeps it).
    fn end_tag(&mut self, name: &str) -> Option<String> {
        let _ = name;
        None
    }
    /// Markup to append once the document ends.
    fn finish(&mut self) -> Option<String> {
        None
    }
}

struct Sink<'v> {
    out: RefCell<String>,
    visitor: RefCell<&'v mut dyn Visitor>,
    raw: RefCell<Option<String>>,
    /// Skipping a replaced element: its name and nesting depth.
    skip: RefCell<Option<(String, usize)>>,
}

fn escape_text(out: &mut String, text: &str) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\u{a0}' => out.push_str("&nbsp;"),
            c => out.push(c),
        }
    }
}

fn escape_attr(out: &mut String, text: &str) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '\u{a0}' => out.push_str("&nbsp;"),
            c => out.push(c),
        }
    }
}

fn write_tag(out: &mut String, tag: &Tag) {
    match tag.kind {
        TagKind::StartTag => {
            out.push('<');
            out.push_str(&tag.name);
            for attr in &tag.attrs {
                out.push(' ');
                if let Some(prefix) = attr.name.prefix.as_ref().filter(|p| !p.is_empty()) {
                    out.push_str(prefix);
                    out.push(':');
                }
                out.push_str(&attr.name.local);
                out.push_str("=\"");
                escape_attr(out, &attr.value);
                out.push('"');
            }
            if tag.self_closing {
                out.push_str(" /");
            }
            out.push('>');
        }
        TagKind::EndTag => {
            out.push_str("</");
            out.push_str(&tag.name);
            out.push('>');
        }
    }
}

impl TokenSink for Sink<'_> {
    type Handle = ();

    fn process_token(&self, token: Token, _line: u64) -> TokenSinkResult<()> {
        let mut out = self.out.borrow_mut();
        {
            let mut skip = self.skip.borrow_mut();
            if let Some((name, depth)) = skip.as_mut() {
                if let Token::TagToken(tag) = &token
                    && &*tag.name == name.as_str()
                {
                    match tag.kind {
                        TagKind::StartTag if !tag.self_closing => *depth += 1,
                        TagKind::EndTag => {
                            *depth -= 1;
                            if *depth == 0 {
                                *skip = None;
                            }
                        }
                        TagKind::StartTag => {}
                    }
                }
                // Raw-text elements inside the skipped subtree still switch tokenizer state.
                return raw_state(&token);
            }
        }
        match token {
            Token::TagToken(mut tag) => match tag.kind {
                TagKind::StartTag => {
                    let decision = self.visitor.borrow_mut().start_tag(&mut tag);
                    let name = tag.name.to_string();
                    match decision {
                        Decision::Keep => {
                            write_tag(&mut out, &tag);
                            let state = raw_state_of(&name, tag.self_closing);
                            if !matches!(state, TokenSinkResult::Continue) {
                                *self.raw.borrow_mut() = Some(name);
                            }
                            state
                        }
                        Decision::Drop => raw_state_of(&name, tag.self_closing),
                        Decision::Markup(markup) => {
                            out.push_str(&markup);
                            raw_state_of(&name, tag.self_closing)
                        }
                        Decision::Replace(markup) => {
                            out.push_str(&markup);
                            if !tag.self_closing && !VOID.contains(&name.as_str()) {
                                *self.skip.borrow_mut() = Some((name.clone(), 1));
                            }
                            raw_state_of(&name, tag.self_closing)
                        }
                    }
                }
                TagKind::EndTag => {
                    let name = tag.name.to_string();
                    if self.raw.borrow().as_deref() == Some(name.as_str()) {
                        *self.raw.borrow_mut() = None;
                    }
                    if let Some(markup) = self.visitor.borrow_mut().end_tag(&name) {
                        out.push_str(&markup);
                    } else if name != "base" {
                        write_tag(&mut out, &tag);
                    }
                    TokenSinkResult::Continue
                }
            },
            Token::CharacterTokens(text) => {
                let raw = self.raw.borrow().clone();
                let replaced = self.visitor.borrow_mut().text(raw.as_deref(), &text);
                let text = replaced.as_deref().unwrap_or(&text);
                match raw.as_deref() {
                    Some(name) if !RCDATA.contains(&name) => out.push_str(text),
                    _ => escape_text(&mut out, text),
                }
                TokenSinkResult::Continue
            }
            Token::NullCharacterToken => {
                out.push('\u{fffd}');
                TokenSinkResult::Continue
            }
            Token::CommentToken(text) => {
                out.push_str("<!--");
                out.push_str(&text);
                out.push_str("-->");
                TokenSinkResult::Continue
            }
            Token::DoctypeToken(doctype) => {
                out.push_str("<!DOCTYPE ");
                out.push_str(doctype.name.as_deref().unwrap_or("html"));
                out.push('>');
                TokenSinkResult::Continue
            }
            Token::EOFToken | Token::ParseError(_) => TokenSinkResult::Continue,
        }
    }
}

fn raw_state(token: &Token) -> TokenSinkResult<()> {
    match token {
        Token::TagToken(tag) if tag.kind == TagKind::StartTag => {
            raw_state_of(&tag.name, tag.self_closing)
        }
        _ => TokenSinkResult::Continue,
    }
}

fn raw_state_of(name: &str, self_closing: bool) -> TokenSinkResult<()> {
    if self_closing {
        return TokenSinkResult::Continue;
    }
    if name == "script" {
        TokenSinkResult::RawData(RawKind::ScriptData)
    } else if RAWTEXT.contains(&name) {
        TokenSinkResult::RawData(RawKind::Rawtext)
    } else if RCDATA.contains(&name) {
        TokenSinkResult::RawData(RawKind::Rcdata)
    } else if name == "plaintext" {
        TokenSinkResult::Plaintext
    } else {
        TokenSinkResult::Continue
    }
}

pub(crate) fn rewrite(html: &str, visitor: &mut dyn Visitor) -> String {
    let sink = Sink {
        out: RefCell::new(String::with_capacity(html.len())),
        visitor: RefCell::new(visitor),
        raw: RefCell::new(None),
        skip: RefCell::new(None),
    };
    let tokenizer = Tokenizer::new(sink, TokenizerOpts::default());
    let queue = BufferQueue::default();
    queue.push_back(StrTendril::from_slice(html));
    while tokenizer.feed(&queue) == TokenizerResult::Script(()) {}
    tokenizer.end();
    let mut out = tokenizer.sink.out.into_inner();
    if let Some(tail) = tokenizer.sink.visitor.into_inner().finish() {
        out.push_str(&tail);
    }
    out
}

pub(crate) fn attribute<'t>(tag: &'t Tag, name: &str) -> Option<&'t str> {
    tag.attrs
        .iter()
        .find(|attr| &*attr.name.local == name)
        .map(|attr| attr.value.as_ref())
}

struct Sanitizer {
    report: SanitizeReport,
}

impl Visitor for Sanitizer {
    fn start_tag(&mut self, tag: &mut Tag) -> Decision {
        let element = tag.name.to_string();
        if element == "base" {
            self.report.base_elements += 1;
            return Decision::Drop;
        }
        if element == "meta"
            && attribute(tag, "http-equiv")
                .is_some_and(|value| value.eq_ignore_ascii_case("refresh"))
        {
            self.report.refresh_elements += 1;
            return Decision::Drop;
        }
        let removed = &mut self.report.removed_urls;
        tag.attrs.retain_mut(|attr| {
            let name = attr.name.local.to_string();
            if name == "srcset" || name == "imagesrcset" {
                let kept = attr
                    .value
                    .split(',')
                    .filter(|candidate| {
                        let url = candidate.split_whitespace().next().unwrap_or("");
                        allowed(&element, "src", &classify_url(url))
                    })
                    .map(str::trim)
                    .collect::<Vec<_>>()
                    .join(", ");
                if kept.is_empty() {
                    removed.push(format!("{element}.{name}"));
                    return false;
                }
                attr.value = StrTendril::from_slice(&kept);
                return true;
            }
            if !URL_ATTRIBUTES.contains(&name.as_str()) {
                return true;
            }
            let kind = classify_url(&attr.value);
            if !allowed(&element, &name, &kind) {
                removed.push(format!("{element}.{name}"));
                return false;
            }
            if let UrlKind::Relative { path, suffix } = kind
                && !path.is_empty()
            {
                // Without its `./` or `/`, such a path could be read as a scheme or a host.
                let start = path.split('/').next().unwrap_or_default();
                let prefix = if start.contains([':', '\\']) {
                    "./"
                } else {
                    ""
                };
                attr.value = StrTendril::from_slice(&format!("{prefix}{path}{suffix}"));
            }
            true
        });
        Decision::Keep
    }
}

/// Sanitize a page for storage and rendering.
///
/// Removes `<base>` and refresh `<meta>`, drops URL attributes with disallowed schemes
/// (`javascript:`, `file:`, `data:` navigation, ...), and normalizes page-relative URLs
/// (other than in `srcset` and CSS) so they resolve against the page origin. Scripts and
/// event handlers are kept: whether they run is the script policy's decision. `srcset` is
/// split at every comma, which breaks a `data:` URL in it.
#[must_use]
pub fn sanitize(html: &str) -> (String, SanitizeReport) {
    let mut sanitizer = Sanitizer {
        report: SanitizeReport::default(),
    };
    let out = rewrite(html, &mut sanitizer);
    (out, sanitizer.report)
}

struct Inliner<'a> {
    assets: &'a BTreeMap<String, String>,
    head: Option<String>,
    head_written: bool,
}

impl Inliner<'_> {
    fn css(&self, text: &str) -> Option<String> {
        let mut out = text.to_owned();
        let mut changed = false;
        for (path, data) in self.assets {
            for quote in ["\"", "'", ""] {
                for prefix in ["", "./", "/"] {
                    let needle = format!("url({quote}{prefix}{path}{quote})");
                    if out.contains(&needle) {
                        out = out.replace(&needle, &format!("url(\"{data}\")"));
                        changed = true;
                    }
                }
            }
        }
        changed.then_some(out)
    }
}

impl Visitor for Inliner<'_> {
    fn start_tag(&mut self, tag: &mut Tag) -> Decision {
        let element = tag.name.to_string();
        for attr in &mut tag.attrs {
            let name = attr.name.local.to_string();
            if name == "style" {
                if let Some(css) = self.css(&attr.value) {
                    attr.value = StrTendril::from_slice(&css);
                }
                continue;
            }
            if !URL_ATTRIBUTES.contains(&name.as_str()) || navigates(&element, &name) {
                continue;
            }
            if let UrlKind::Relative { path, .. } = classify_url(&attr.value)
                && let Some(data) = self.assets.get(&path)
            {
                attr.value = StrTendril::from_slice(data);
            }
        }
        if !self.head_written
            && let Some(head) = &self.head
            && matches!(element.as_str(), "head")
        {
            self.head_written = true;
            return Decision::Replace(format!("{}{head}", start_tag_markup(tag)));
        }
        Decision::Keep
    }

    fn text(&mut self, element: Option<&str>, text: &str) -> Option<String> {
        (element == Some("style")).then(|| self.css(text)).flatten()
    }
}

fn start_tag_markup(tag: &Tag) -> String {
    let mut out = String::new();
    let mut open = tag.clone();
    open.self_closing = false;
    write_tag(&mut out, &open);
    out
}

/// Inline assets as data URLs and insert head markup.
///
/// Rewrites asset references (URL attributes, `style` attributes and `<style>` `url(...)`)
/// to the given data URLs, keyed by normalized relative path, and inserts `head_markup` at
/// the start of `<head>` (or the start of the document when it has no `<head>`). `srcset` and
/// navigating attributes (`href` outside `<link>`, `action`, ...) are left as written.
///
/// With `head_markup`, the content of an existing `<head>` is currently lost: only its start
/// tag and `head_markup` are written, and everything through `</head>` (the rest of the
/// document when there is none) is dropped.
#[must_use]
pub fn inline_assets(
    html: &str,
    data_urls: &BTreeMap<String, String>,
    head_markup: Option<&str>,
) -> String {
    let mut inliner = Inliner {
        assets: data_urls,
        head: head_markup.map(ToOwned::to_owned),
        head_written: false,
    };
    let out = rewrite(html, &mut inliner);
    match (head_markup, inliner.head_written) {
        (Some(head), false) => format!("{head}{out}"),
        _ => out,
    }
}

struct Patcher<'a> {
    id: &'a str,
    replacement: &'a str,
    found: bool,
}

impl Visitor for Patcher<'_> {
    fn start_tag(&mut self, tag: &mut Tag) -> Decision {
        if !self.found && attribute(tag, "id") == Some(self.id) {
            self.found = true;
            return Decision::Replace(self.replacement.to_owned());
        }
        Decision::Keep
    }
}

/// Replace the element whose `id` is `id` (with its content) by `replacement`. Returns
/// `None` when no element has that id.
///
/// Only the first such element is replaced. It ends at its matching end tag: when that is
/// never written (an implied `</p>`, say), the rest of the document is replaced with it.
#[must_use]
pub fn replace_element(html: &str, id: &str, replacement: &str) -> Option<String> {
    let mut patcher = Patcher {
        id,
        replacement,
        found: false,
    };
    let out = rewrite(html, &mut patcher);
    patcher.found.then_some(out)
}

/// Prefix of bridge element names (`bc-cite`, `bc-file`, `bc-section`).
pub const BRIDGE_PREFIX: &str = "bc-";

/// A bridge element (`bc-*`) as a [`BridgeRewriter`] sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeElement {
    /// Element name, lowercase (`bc-cite`).
    pub name: String,
    /// Attributes by lowercase name (the first of repeated names), values decoded.
    pub attributes: BTreeMap<String, String>,
    /// Position among the document's bridge elements, from 0, in document order.
    pub index: usize,
}

impl BridgeElement {
    /// The attribute `name`, trimmed, when present and not empty.
    #[must_use]
    pub fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes
            .get(name)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
    }
}

/// Rewrites the bridge elements of a document (see [`rewrite_bridge`]).
pub trait BridgeRewriter {
    /// The start of `element`: markup emitted instead of its start tag, or `None` to keep it.
    fn start(&mut self, element: &BridgeElement) -> Option<String>;

    /// The end of `element` (its end tag, an enclosing bridge element's end, or the end of the
    /// document when it was never closed): markup emitted instead of its end tag, or `None`
    /// to write `</name>`.
    fn end(&mut self, element: &BridgeElement) -> Option<String>;

    /// Text outside raw-text elements, as decoded; `inside` is the innermost open bridge
    /// element.
    fn text(&mut self, inside: Option<&BridgeElement>, text: &str) {
        let _ = (inside, text);
    }
}

struct Bridge<'r> {
    rewriter: &'r mut dyn BridgeRewriter,
    open: Vec<BridgeElement>,
    count: usize,
}

impl Bridge<'_> {
    fn close(&mut self, element: &BridgeElement) -> String {
        self.rewriter
            .end(element)
            .unwrap_or_else(|| format!("</{}>", element.name))
    }
}

impl Visitor for Bridge<'_> {
    fn start_tag(&mut self, tag: &mut Tag) -> Decision {
        if !tag.name.starts_with(BRIDGE_PREFIX) {
            return Decision::Keep;
        }
        let mut attributes = BTreeMap::new();
        for attr in &tag.attrs {
            attributes
                .entry(attr.name.local.to_string())
                .or_insert_with(|| attr.value.to_string());
        }
        let element = BridgeElement {
            name: tag.name.to_string(),
            attributes,
            index: self.count,
        };
        self.count += 1;
        let start = self.rewriter.start(&element);
        // A bridge element is never void: `<bc-cite ... />` is an empty element.
        if tag.self_closing {
            let mut open = tag.clone();
            open.self_closing = false;
            let mut markup = start.unwrap_or_else(|| {
                let mut markup = String::new();
                write_tag(&mut markup, &open);
                markup
            });
            markup.push_str(&self.close(&element));
            return Decision::Markup(markup);
        }
        self.open.push(element);
        start.map_or(Decision::Keep, Decision::Markup)
    }

    fn text(&mut self, element: Option<&str>, text: &str) -> Option<String> {
        if element.is_none() {
            self.rewriter.text(self.open.last(), text);
        }
        None
    }

    fn end_tag(&mut self, name: &str) -> Option<String> {
        if !name.starts_with(BRIDGE_PREFIX) {
            return None;
        }
        // A stray end tag is dropped; one closing an outer element closes the inner ones too.
        let Some(position) = self.open.iter().rposition(|open| open.name == name) else {
            return Some(String::new());
        };
        let mut markup = String::new();
        while self.open.len() > position {
            let Some(element) = self.open.pop() else {
                break;
            };
            markup.push_str(&self.close(&element));
        }
        Some(markup)
    }

    fn finish(&mut self) -> Option<String> {
        let mut markup = String::new();
        while let Some(element) = self.open.pop() {
            markup.push_str(&self.close(&element));
        }
        (!markup.is_empty()).then_some(markup)
    }
}

/// Rewrite the bridge elements (`bc-*`) of `html` with `rewriter`, keeping everything else
/// as the tokenizer saw it.
///
/// Elements inside raw-text elements (`<script>`, `<style>`, ...) are text, not elements.
/// Every bridge element is closed exactly once: a self-closing tag (`<bc-cite ... />`) is an
/// empty element, a bridge end tag closes the inner bridge elements still open or is dropped
/// when stray, and elements open at the end of the document are closed there.
#[must_use]
pub fn rewrite_bridge(html: &str, rewriter: &mut dyn BridgeRewriter) -> String {
    let mut bridge = Bridge {
        rewriter,
        open: Vec::new(),
        count: 0,
    };
    rewrite(html, &mut bridge)
}

/// The start tag of an element a [`ElementRewriter`] wants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElementStart {
    /// Element name, lowercase.
    pub name: String,
    /// Attributes in document order, by lowercase name, values decoded.
    pub attributes: Vec<(String, String)>,
    /// Whether the tag was written self-closing.
    pub self_closing: bool,
}

impl ElementStart {
    /// The first attribute `name`, when present.
    #[must_use]
    pub fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// The start tag with `attributes` (escaped), as markup.
    #[must_use]
    pub fn markup(name: &str, attributes: &[(String, String)]) -> String {
        let mut out = format!("<{name}");
        for (key, value) in attributes {
            out.push(' ');
            out.push_str(key);
            out.push_str("=\"");
            escape_attr(&mut out, value);
            out.push('"');
        }
        out.push('>');
        out
    }
}

/// Rewrites chosen elements of a document (see [`rewrite_elements`]).
pub trait ElementRewriter {
    /// Whether the rewriter sees elements named `name` (lowercase).
    fn wants(&self, name: &str) -> bool;

    /// The start of a wanted element: markup emitted instead of its start tag, or `None` to
    /// keep it.
    ///
    /// Replacing the start tag of a raw-text element (`<script>`, `<style>`) makes its
    /// content be handled as ordinary text: reported to [`Self::text`] and escaped.
    fn start(&mut self, element: &ElementStart) -> Option<String>;

    /// The end tag of a wanted element: markup emitted instead, or `None` to keep it.
    fn end(&mut self, name: &str) -> Option<String> {
        let _ = name;
        None
    }

    /// Text outside raw-text elements, as decoded.
    fn text(&mut self, text: &str) {
        let _ = text;
    }
}

struct Elements<'r> {
    rewriter: &'r mut dyn ElementRewriter,
}

impl Visitor for Elements<'_> {
    fn start_tag(&mut self, tag: &mut Tag) -> Decision {
        if !self.rewriter.wants(&tag.name) {
            return Decision::Keep;
        }
        let element = ElementStart {
            name: tag.name.to_string(),
            attributes: tag
                .attrs
                .iter()
                .map(|attr| (attr.name.local.to_string(), attr.value.to_string()))
                .collect(),
            self_closing: tag.self_closing,
        };
        self.rewriter
            .start(&element)
            .map_or(Decision::Keep, Decision::Markup)
    }

    fn text(&mut self, element: Option<&str>, text: &str) -> Option<String> {
        if element.is_none() {
            self.rewriter.text(text);
        }
        None
    }

    fn end_tag(&mut self, name: &str) -> Option<String> {
        if self.rewriter.wants(name) {
            self.rewriter.end(name)
        } else {
            None
        }
    }
}

/// Rewrite the elements of `html` that `rewriter` wants, keeping everything else as the
/// tokenizer saw it. Elements inside raw-text elements (`<script>`, `<style>`) are text.
#[must_use]
pub fn rewrite_elements(html: &str, rewriter: &mut dyn ElementRewriter) -> String {
    rewrite(html, &mut Elements { rewriter })
}

/// A URL query component: unreserved bytes and `/` kept, everything else percent-encoded.
#[must_use]
pub fn url_component(text: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~/".contains(&byte) {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// The `bcode://` link of a bridge element of a page shown outside a review.
///
/// A citation (`<bc-cite ref file lines side>`) becomes `bcode://cite?…` with what it names, a
/// file (`<bc-file path line>`) becomes `bcode://open?file=…&line=…`. `None` for elements that
/// name nothing to open.
#[must_use]
pub fn bridge_href(element: &BridgeElement) -> Option<String> {
    let mut query = Vec::new();
    match element.name.as_str() {
        "bc-cite" => {
            for (name, key) in [
                ("ref", "id"),
                ("file", "file"),
                ("lines", "lines"),
                ("side", "side"),
            ] {
                if let Some(value) = element.attribute(name) {
                    query.push(format!("{key}={}", url_component(value)));
                }
            }
            (!query.is_empty()).then(|| format!("bcode://cite?{}", query.join("&")))
        }
        "bc-file" => {
            let path = element
                .attribute("path")
                .or_else(|| element.attribute("file"))?;
            query.push(format!("file={}", url_component(path)));
            if let Some(line) = element.attribute("line") {
                query.push(format!("line={}", url_component(line)));
            }
            Some(format!("bcode://open?{}", query.join("&")))
        }
        _ => None,
    }
}

#[derive(Default)]
struct BridgeLinks(crate::components::Components);

impl BridgeRewriter for BridgeLinks {
    fn start(&mut self, element: &BridgeElement) -> Option<String> {
        if let Some(markup) = self.0.start(element) {
            return Some(markup);
        }
        let mut out = String::new();
        let href = bridge_href(element);
        out.push_str(if href.is_some() {
            "<a class=\""
        } else {
            "<span class=\""
        });
        escape_attr(&mut out, &element.name);
        if let Some(href) = href {
            out.push_str("\" href=\"");
            escape_attr(&mut out, &href);
        }
        out.push_str("\">");
        Some(out)
    }

    fn end(&mut self, element: &BridgeElement) -> Option<String> {
        if let Some(markup) = self.0.end(element) {
            return Some(markup);
        }
        Some(if bridge_href(element).is_some() {
            "</a>".to_owned()
        } else {
            "</span>".to_owned()
        })
    }
}

/// `html` with its bridge elements (`bc-*`) as plain HTML.
///
/// Citations and file references become `bcode://` links ([`bridge_href`]) around their
/// content, [components](crate::components) expand, and other bridge elements become spans, so
/// a page shown outside a review keeps their text and links. A document with neither `<bc-`
/// nor `<BC-` in it is returned unchanged.
#[must_use]
pub fn link_bridge(html: &str) -> String {
    if !html.contains("<bc-") && !html.contains("<BC-") {
        return html.to_owned();
    }
    rewrite_bridge(html, &mut BridgeLinks::default())
}

/// Text content and title of a document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DocumentText {
    /// `<title>` text, if any.
    pub title: Option<String>,
    /// Visible text, one line per block, whitespace collapsed.
    pub text: String,
}

const BLOCKS: &[&str] = &[
    "p",
    "div",
    "br",
    "li",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "tr",
    "table",
    "section",
    "article",
    "ul",
    "ol",
    "pre",
    "blockquote",
    "hr",
    "header",
    "footer",
    "main",
    "nav",
    "figure",
    "figcaption",
    "dt",
    "dd",
    "details",
    "summary",
    "caption",
];
const HIDDEN: &[&str] = &["script", "style", "template", "head", "title", "noscript"];

struct TextCollector {
    out: DocumentText,
    line: String,
    hidden: Vec<String>,
    title: Option<String>,
}

impl TextCollector {
    fn break_line(&mut self) {
        let line = self.line.split_whitespace().collect::<Vec<_>>().join(" ");
        if !line.is_empty() {
            if !self.out.text.is_empty() {
                self.out.text.push('\n');
            }
            self.out.text.push_str(&line);
        }
        self.line.clear();
    }
}

struct TextSink(RefCell<TextCollector>);

impl TokenSink for TextSink {
    type Handle = ();

    fn process_token(&self, token: Token, _line: u64) -> TokenSinkResult<()> {
        let mut state = self.0.borrow_mut();
        match token {
            Token::TagToken(tag) => {
                let name = tag.name.to_string();
                match tag.kind {
                    TagKind::StartTag => {
                        if BLOCKS.contains(&name.as_str()) {
                            state.break_line();
                        }
                        if matches!(name.as_str(), "td" | "th") {
                            state.line.push(' ');
                        }
                        if HIDDEN.contains(&name.as_str()) && !tag.self_closing {
                            state.hidden.push(name.clone());
                            if name == "title" {
                                state.title = Some(String::new());
                            }
                        }
                        if name == "img"
                            && state.hidden.is_empty()
                            && let Some(alt) = attribute(&tag, "alt")
                        {
                            state.line.push_str(alt);
                            state.line.push(' ');
                        }
                        return raw_state_of(&name, tag.self_closing);
                    }
                    TagKind::EndTag => {
                        if state.hidden.last() == Some(&name) {
                            state.hidden.pop();
                            if name == "title"
                                && let Some(title) = state.title.take()
                            {
                                let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
                                if !title.is_empty() && state.out.title.is_none() {
                                    state.out.title = Some(title);
                                }
                            }
                        }
                        if BLOCKS.contains(&name.as_str()) {
                            state.break_line();
                        }
                    }
                }
            }
            Token::CharacterTokens(text) => {
                if state.hidden.last().map(String::as_str) == Some("title") {
                    if let Some(title) = state.title.as_mut() {
                        title.push_str(&text);
                    }
                } else if state.hidden.is_empty() {
                    state.line.push_str(&text);
                }
            }
            _ => {}
        }
        TokenSinkResult::Continue
    }
}

/// Visible text and title of a document (scripts, styles and templates excluded).
///
/// `<head>` and `<noscript>` content is excluded too, so a `<head>` without its `</head>`
/// hides all the text after it.
#[must_use]
pub fn document_text(html: &str) -> DocumentText {
    let sink = TextSink(RefCell::new(TextCollector {
        out: DocumentText::default(),
        line: String::new(),
        hidden: Vec::new(),
        title: None,
    }));
    let tokenizer = Tokenizer::new(sink, TokenizerOpts::default());
    let queue = BufferQueue::default();
    queue.push_back(StrTendril::from_slice(html));
    while tokenizer.feed(&queue) == TokenizerResult::Script(()) {}
    tokenizer.end();
    let mut state = tokenizer.sink.0.into_inner();
    state.break_line();
    state.out
}

#[cfg(test)]
mod tests {
    /// Every prefix of a page sanitizes safely: an incomplete trailing tag is dropped at the
    /// end of input, never emitted with a half-written attribute, so no prefix carries a
    /// disallowed URL. (Scripts and handlers are kept; whether they run is the script
    /// policy's decision, and pages still being written never run them.)
    #[test]
    fn every_prefix_of_a_hostile_page_sanitizes_safely() {
        let hostile = "<p>ok</p><img src=\"javascript:alert(1)\" alt=\"x\">\
                       <a href=\"javascript:alert(3)\">x</a>\
                       <a href=\"file:///etc/passwd\">f</a><img src=\"https://ok.example/a.png\">\
                       <p>end</p>";
        for (cut, _) in hostile.char_indices().chain([(hostile.len(), ' ')]) {
            let prefix = &hostile[..cut];
            let (out, _) = super::sanitize(prefix);
            let lower = out.to_ascii_lowercase();
            for forbidden in ["javascript", "file:"] {
                assert!(
                    !lower.contains(forbidden),
                    "prefix {cut} emits {forbidden}: {out}"
                );
            }
            // A tag still being written adds nothing to the output.
            if let Some(open) = prefix.rfind('<')
                && !prefix[open..].contains('>')
                && prefix[open + 1..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic())
            {
                assert_eq!(out, super::sanitize(&prefix[..open]).0, "prefix {cut}");
            }
        }
    }

    use super::*;

    #[test]
    fn sanitize_removes_base_refresh_and_unsafe_urls() {
        let (out, report) = sanitize(
            "<base href=\"https://evil.example/\"><meta http-equiv=Refresh content=\"0;url=x\">\
             <a href=\"java\tscript:alert(1)\">x</a><a href=\"https://ok.example/\">ok</a>\
             <a href=\"data:text/html,hi\">d</a><img src=\"data:image/png;base64,AA\">\
             <img src=\"file:///etc/passwd\"><a href=\"bcode://open?file=a.rs\">b</a>",
        );
        assert_eq!(report.base_elements, 1);
        assert_eq!(report.refresh_elements, 1);
        assert_eq!(report.removed_urls, ["a.href", "a.href", "img.src"]);
        assert!(!out.contains("<base"));
        assert!(!out.contains("javascript"));
        assert!(!out.contains("file:"));
        assert!(out.contains("href=\"https://ok.example/\""));
        assert!(out.contains("src=\"data:image/png;base64,AA\""));
        assert!(out.contains("href=\"bcode://open?file=a.rs\""));
    }

    /// Forbidden schemes in the padded and mixed forms a browser still reads as the scheme.
    #[test]
    fn sanitize_finds_padded_and_mixed_forms_of_forbidden_schemes() {
        for (element, attribute, schemes) in [
            (
                "a",
                "href",
                &["javascript", "vbscript", "file", "data", "blob", "about"][..],
            ),
            (
                "img",
                "src",
                &["javascript", "vbscript", "file", "mailto", "about"][..],
            ),
        ] {
            for scheme in schemes {
                let (first, rest) = scheme.split_at(1);
                let mixed: String = scheme
                    .chars()
                    .enumerate()
                    .map(|(at, c)| {
                        if at % 2 == 0 {
                            c.to_ascii_uppercase()
                        } else {
                            c
                        }
                    })
                    .collect();
                for padding in ["\t", "\n", "\r\n"] {
                    for count in [1, 63, 64, 65, 5_000] {
                        let padding = padding.repeat(count);
                        for value in [
                            format!("{padding}{scheme}:x"),
                            format!("{first}{padding}{rest}:x"),
                            format!("{scheme}{padding}:x"),
                            format!("\u{1}  {padding}{mixed}{padding}:{padding}x"),
                        ] {
                            assert_eq!(
                                classify_url(&value),
                                UrlKind::Absolute {
                                    scheme: (*scheme).to_owned()
                                },
                                "{value:?}"
                            );
                            let (out, report) =
                                sanitize(&format!("<{element} {attribute}=\"{value}\">x"));
                            assert_eq!(
                                report.removed_urls,
                                [format!("{element}.{attribute}")],
                                "{value:?}"
                            );
                            assert!(!out.contains(attribute), "{out}");
                        }
                    }
                }
                // Relative addresses stay relative when their path is normalized.
                for value in [
                    format!("./{scheme}:x"),
                    format!("/{scheme}:x"),
                    format!("a/../{mixed}:x"),
                    format!("/\t./{first}\n{rest}:x"),
                ] {
                    let (out, _) = sanitize(&format!("<{element} {attribute}=\"{value}\">"));
                    let kept = out.split('"').nth(1).expect("attribute");
                    assert!(
                        matches!(classify_url(kept), UrlKind::Relative { .. }),
                        "{value:?} became {kept:?}"
                    );
                }
            }
        }
        assert_eq!(classify_url("/\t/host/a"), UrlKind::NetworkPath);
        let long = format!("{}:x", "a".repeat(100));
        assert!(matches!(classify_url(&long), UrlKind::Absolute { .. }));
    }

    #[test]
    fn sanitize_normalizes_relative_urls_and_keeps_raw_text() {
        let (out, report) = sanitize(
            "<img src=\"/img/../chart.png?x=1\"><a href=\"#sec\">s</a>\
             <style>a > b { color: red }</style><script>if (a < b) {}</script><p>1 &lt; 2</p>",
        );
        assert!(report.is_clean());
        assert!(out.contains("src=\"chart.png?x=1\""), "{out}");
        assert!(out.contains("href=\"#sec\""));
        assert!(out.contains("<style>a > b { color: red }</style>"));
        assert!(out.contains("<script>if (a < b) {}</script>"));
        assert!(out.contains("<p>1 &lt; 2</p>"));
    }

    #[test]
    fn srcset_keeps_only_allowed_candidates() {
        let (out, report) = sanitize("<img srcset=\"a.png 1x, javascript:x 2x\">");
        assert!(out.contains("srcset=\"a.png 1x\""), "{out}");
        assert!(report.is_clean());
    }

    #[test]
    fn replace_element_swaps_the_matching_subtree() {
        let html = "<div id=a><p id=b>old <b>x</b></p><p>keep</p></div>";
        let out = replace_element(html, "b", "<p id=b>new</p>").unwrap();
        assert_eq!(out, "<div id=\"a\"><p id=b>new</p><p>keep</p></div>");
        assert!(replace_element(html, "missing", "").is_none());
        let nested =
            replace_element("<div id=x><div>in</div></div><i>after</i>", "x", "<b>y</b>").unwrap();
        assert_eq!(nested, "<b>y</b><i>after</i>");
    }

    #[test]
    fn document_text_separates_table_cells() {
        let text = document_text(
            "<table><tr><th>Area</th><th>Change</th></tr><tr><td>A</td><td>B</td></tr></table>",
        );
        assert_eq!(text.text, "Area Change\nA B");
    }

    #[test]
    fn document_text_extracts_title_and_blocks() {
        let text = document_text(
            "<html><head><title> My  Page </title><style>p{}</style></head>\
             <body><h1>Head</h1><p>one\n two</p><script>nope()</script><img alt=\"chart\"></body></html>",
        );
        assert_eq!(text.title.as_deref(), Some("My Page"));
        assert_eq!(text.text, "Head\none two\nchart");
    }

    #[test]
    fn inline_assets_rewrites_references_and_inserts_head_markup() {
        let assets = BTreeMap::from([("a.png".to_owned(), "data:image/png;base64,AA".to_owned())]);
        let out = inline_assets(
            "<html><head></head><body><img src=\"./a.png\"><a href=\"a.png\">l</a>\
             <style>b{background:url(a.png)}</style></body></html>",
            &assets,
            Some("<meta charset=\"utf-8\">"),
        );
        assert!(out.contains("<head><meta charset=\"utf-8\">"), "{out}");
        assert!(out.contains("<img src=\"data:image/png;base64,AA\">"));
        assert!(
            out.contains("<a href=\"a.png\">"),
            "navigations are not inlined"
        );
        assert!(out.contains("url(\"data:image/png;base64,AA\")"));
        let headless = inline_assets("<p>x</p>", &assets, Some("<meta x>"));
        assert!(headless.starts_with("<meta x><p>"));
    }

    /// Records bridge elements and wraps them in brackets naming their attributes.
    #[derive(Default)]
    struct Recorder {
        seen: Vec<(String, usize)>,
        text: Vec<(Option<String>, String)>,
    }

    impl BridgeRewriter for Recorder {
        fn start(&mut self, element: &BridgeElement) -> Option<String> {
            self.seen.push((element.name.clone(), element.index));
            Some(format!(
                "[{}{}",
                element.name,
                element
                    .attribute("ref")
                    .map_or_default(|value| format!(" {value}"))
            ))
        }

        fn end(&mut self, element: &BridgeElement) -> Option<String> {
            Some(format!("/{}]", element.name))
        }

        fn text(&mut self, inside: Option<&BridgeElement>, text: &str) {
            self.text
                .push((inside.map(|element| element.name.clone()), text.to_owned()));
        }
    }

    #[test]
    fn bridge_elements_are_rewritten_and_always_closed_once() {
        let mut recorder = Recorder::default();
        let out = rewrite_bridge(
            "<p>a <bc-cite REF=\"c1\" ref=\"x\">one</bc-cite> <bc-cite ref=\"c2\"/>\
             <bc-section id=s><bc-cite ref=c3>open</bc-section></bc-file>\
             <script>\"<bc-cite ref=no>\"</script><bc-file path=a>tail",
            &mut recorder,
        );
        assert_eq!(
            out,
            "<p>a [bc-cite c1one/bc-cite] [bc-cite c2/bc-cite]\
             [bc-section[bc-cite c3open/bc-cite]/bc-section]\
             <script>\"<bc-cite ref=no>\"</script>[bc-filetail/bc-file]",
            "an outer end closes inner elements, a stray end is dropped, the end of the \
             document closes what is open, and raw text is never parsed"
        );
        assert_eq!(
            recorder
                .seen
                .iter()
                .map(|(name, index)| format!("{name}@{index}"))
                .collect::<Vec<_>>(),
            [
                "bc-cite@0",
                "bc-cite@1",
                "bc-section@2",
                "bc-cite@3",
                "bc-file@4"
            ]
        );
        assert!(
            recorder
                .text
                .contains(&(Some("bc-cite".to_owned()), "open".to_owned()))
        );
    }

    #[test]
    fn bridge_elements_become_links_outside_a_review() {
        let html = link_bridge(
            "<p><bc-cite file=\"src/a b.rs\" lines=\"3-5\">the cap</bc-cite> and \
             <bc-cite ref=\"c2\">gap</bc-cite> in <bc-file path=\"x.rs\" line=\"4\">x</bc-file> \
             <bc-diff>d</bc-diff><script>'<bc-cite>'</script></p>",
        );
        assert!(
            html.contains("<a class=\"bc-cite\" href=\"bcode://cite?file=src/a%20b.rs&amp;lines=3-5\">the cap</a>"),
            "{html}"
        );
        assert!(
            html.contains("href=\"bcode://cite?id=c2\">gap</a>"),
            "{html}"
        );
        assert!(
            html.contains("href=\"bcode://open?file=x.rs&amp;line=4\">x</a>"),
            "{html}"
        );
        assert!(html.contains("<span class=\"bc-diff\">d</span>"), "{html}");
        assert!(html.contains("'<bc-cite>'"), "script text is kept: {html}");
        assert_eq!(link_bridge("<p>plain</p>"), "<p>plain</p>");
    }

    #[test]
    fn guide_link_schemes_survive_sanitizing() {
        let (out, report) = sanitize(
            "<a href=\"page:layers#l1\">a</a><a href=\"pr:7\">b</a><a href=\"src/a.rs@base#L2\">c</a>",
        );
        assert!(report.is_clean(), "{report:?}");
        assert!(out.contains("href=\"page:layers#l1\""), "{out}");
        assert!(out.contains("href=\"pr:7\""), "{out}");
        assert!(out.contains("href=\"src/a.rs@base#L2\""), "{out}");
    }

    #[test]
    fn element_rewriters_see_only_the_elements_they_want() {
        struct Links(Vec<String>);
        impl ElementRewriter for Links {
            fn wants(&self, name: &str) -> bool {
                name == "a"
            }
            fn start(&mut self, element: &ElementStart) -> Option<String> {
                let href = element.attribute("href").unwrap_or_default().to_owned();
                self.0.push(href.clone());
                Some(ElementStart::markup(
                    "a",
                    &[("data-href".to_owned(), format!("{href}\""))],
                ))
            }
            fn end(&mut self, _name: &str) -> Option<String> {
                Some(" !</a>".to_owned())
            }
        }
        let mut links = Links(Vec::new());
        let out = rewrite_elements(
            "<p><a href=\"x\">one</a> <b>two</b><script>\"<a href=y>\"</script></p>",
            &mut links,
        );
        assert_eq!(links.0, ["x"]);
        assert!(out.contains("<a data-href=\"x&quot;\">one !</a>"), "{out}");
        assert!(out.contains("<b>two</b>"), "{out}");
        assert!(out.contains("<a href=y>"), "{out}");
    }
}
