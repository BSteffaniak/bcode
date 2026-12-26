//! Pages guides: agent-authored pages attached to a review, as guide sections (see
//! `docs/agent-authored-guides.md`).
//!
//! [`build`] turns the pages of one guide version into its outline and citations. Each page
//! becomes one section (`SectionKind::Topic { key: "page" }`, HTML), whose links are resolved
//! with [`super::links`]:
//!
//! * a file range becomes an inline `<bc-cite>` (its excerpt, when the link wraps code, is the
//!   quote), which the ordinary write path checks, stores and rewrites to a citation reference;
//! * a whole file becomes a `<bc-file>` link;
//! * layers, other pages and anchors become `bcode://` links ([`layer_href`],
//!   [`section_href`]) keeping the original `href` as `data-href`;
//! * what looks like a review link but names nothing gets the `bc-broken` class and a visible
//!   `⚠`, with the reason as its title;
//! * `h1`–`h3` headings become the section's parts (its outline entries), with ids added where
//!   missing.
//!
//! The result is derived: rebuilding a version from its pages gives the same document.

use super::cite::{CitationReader, check_citations};
use super::links::{self, LinkContext, Resolution, parse_href};
use super::write::{self, GuideOp, SectionWrite, Writer};
use bcode_code_review_models::{
    Citation, GUIDE_PAGE_SECTION_KEY, GrantMode, GuideVersion, MAX_GUIDE_CITATIONS,
    MAX_GUIDE_DOCUMENT_BYTES, MAX_GUIDE_PAGE_BODY_BYTES, ReviewLineSide, Section, SectionPart,
};
use bcode_page::html::{ElementRewriter, ElementStart, rewrite_elements, url_component};
use std::collections::{BTreeMap, BTreeSet};

/// The class of a link that looks like a review link but names nothing.
pub const BROKEN_CLASS: &str = "bc-broken";
/// The attribute naming what kind of review link an `<a>` became (`layer`, `page`, `anchor`).
pub const LINK_KIND_ATTRIBUTE: &str = "data-bc-link";
/// Non-whitespace characters code inside a link needs to be checked as its excerpt.
pub const MIN_EXCERPT_CHARS: usize = 12;
/// Longest heading id kept as a part id, in bytes.
const MAX_PART_ID_BYTES: usize = 64;
/// Share of the document bound the page bodies of one version may take.
const MAX_BODIES_BYTES: usize = MAX_GUIDE_DOCUMENT_BYTES * 3 / 4;

/// One page to build into a section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageInput {
    /// The page id.
    pub page_id: String,
    /// The section it becomes.
    pub section_id: String,
    /// Its title, when the page names one.
    pub title: Option<String>,
    /// Its HTML.
    pub html: String,
}

/// A link that did not resolve, for the writer and the trust summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokenLink {
    /// The page.
    pub page_id: String,
    /// The `href` as written.
    pub href: String,
    /// Machine-readable code.
    pub code: String,
    /// One actionable sentence.
    pub message: String,
}

/// What [`build`] made.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PagesDocument {
    /// One section per page, in order.
    pub outline: Vec<Section>,
    /// Their citations, by id.
    pub citations: BTreeMap<String, Citation>,
    /// Links that look like review links but name nothing (citations with problems are in
    /// [`Self::citations`]).
    pub broken: Vec<BrokenLink>,
    /// File links left as ordinary links because the version reached its citation bound.
    pub unchecked: usize,
}

impl PagesDocument {
    /// Put the document into `version` (its outline and citations; nothing is retired).
    pub fn apply_to(self, version: &mut GuideVersion) {
        version.outline = self.outline;
        version.citations = self.citations;
        version.retired_sections.clear();
    }
}

/// The `bcode://` link of layer `number` (source `source_id`).
#[must_use]
pub fn layer_href(number: u64, source_id: &str) -> String {
    format!(
        "bcode://layer?pr={number}&source={}",
        url_component(source_id)
    )
}

/// The pull request number and source a [`layer_href`] names.
#[must_use]
pub fn layer_of_href(href: &str) -> Option<(u64, Option<String>)> {
    let query = href.trim().strip_prefix("bcode://layer?")?;
    let pairs = query_pairs(query);
    let number = pairs.get("pr")?.parse().ok()?;
    Some((number, pairs.get("source").cloned()))
}

/// The `bcode://` link of section `section_id` of the guide, at `anchor`.
#[must_use]
pub fn section_href(section_id: &str, anchor: Option<&str>) -> String {
    let mut href = format!("bcode://guide-page?section={}", url_component(section_id));
    if let Some(anchor) = anchor {
        href.push_str("&anchor=");
        href.push_str(&url_component(anchor));
    }
    href
}

/// The section and anchor a [`section_href`] names.
#[must_use]
pub fn section_of_href(href: &str) -> Option<(String, Option<String>)> {
    let query = href.trim().strip_prefix("bcode://guide-page?")?;
    let pairs = query_pairs(query);
    Some((pairs.get("section")?.clone(), pairs.get("anchor").cloned()))
}

fn query_pairs(query: &str) -> BTreeMap<String, String> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(key, value)| (key.to_owned(), percent_decode(value)))
        .collect()
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let Some(hex) = text.get(index + 1..index + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_owned())
}

/// A heading id: lowercase letters, digits and `-` from `text`.
#[must_use]
pub fn slug(text: &str) -> String {
    let mut slug = String::new();
    for character in text.chars().flat_map(char::to_lowercase) {
        if character.is_alphanumeric() {
            slug.push(character);
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }
    let mut slug = slug.trim_end_matches('-').to_owned();
    while slug.len() > MAX_PART_ID_BYTES {
        slug.pop();
    }
    if slug.is_empty() {
        "section".to_owned()
    } else {
        slug
    }
}

fn usable_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_PART_ID_BYTES
        && id
            .chars()
            .all(|character| character.is_alphanumeric() || "-_.".contains(character))
}

fn is_heading(name: &str) -> bool {
    matches!(name, "h1" | "h2" | "h3")
}

/// One `<a>` of a page as the scan found it.
#[derive(Debug, Clone, Default)]
struct Anchor {
    href: Option<String>,
    /// The text of the link that is code (inside `<code>` or `<pre>`, within the link or
    /// around it): its excerpt.
    code: String,
    quote: Option<String>,
}

/// One heading as the scan found it.
#[derive(Debug, Clone, Default)]
struct Heading {
    id: Option<String>,
    text: String,
}

/// First pass: every `<a>` with its text and whether it is code, and every heading.
#[derive(Default)]
struct Scan {
    anchors: Vec<Anchor>,
    headings: Vec<Heading>,
    open_anchors: Vec<usize>,
    open_heading: Option<usize>,
    code_depth: usize,
    title: Option<String>,
    in_title: bool,
}

impl ElementRewriter for Scan {
    fn wants(&self, name: &str) -> bool {
        matches!(name, "a" | "code" | "pre" | "title") || is_heading(name)
    }

    fn start(&mut self, element: &ElementStart) -> Option<String> {
        match element.name.as_str() {
            "a" => {
                let index = self.anchors.len();
                self.anchors.push(Anchor {
                    href: element.attribute("href").map(str::to_owned),
                    code: String::new(),
                    quote: element.attribute("data-quote").map(str::to_owned),
                });
                if !element.self_closing {
                    self.open_anchors.push(index);
                }
            }
            "code" | "pre" if !element.self_closing => self.code_depth += 1,
            "title" => self.in_title = true,
            name if is_heading(name) => {
                self.open_heading = Some(self.headings.len());
                self.headings.push(Heading {
                    id: element.attribute("id").map(str::to_owned),
                    text: String::new(),
                });
            }
            _ => {}
        }
        None
    }

    fn end(&mut self, name: &str) -> Option<String> {
        match name {
            "a" => {
                self.open_anchors.pop();
            }
            "code" | "pre" => self.code_depth = self.code_depth.saturating_sub(1),
            "title" => self.in_title = false,
            name if is_heading(name) => self.open_heading = None,
            _ => {}
        }
        None
    }

    fn text(&mut self, text: &str) {
        if self.code_depth > 0 {
            for &open in &self.open_anchors {
                self.anchors[open].code.push_str(text);
            }
        }
        if let Some(heading) = self.open_heading {
            self.headings[heading].text.push_str(text);
        }
        if self.in_title {
            self.title.get_or_insert_with(String::new).push_str(text);
        }
    }
}

/// What one `<a>` becomes.
#[derive(Debug, Clone)]
enum Rewrite {
    Keep,
    Cite(Vec<(String, String)>),
    File(Vec<(String, String)>),
    Link(Vec<(String, String)>),
    Broken(Vec<(String, String)>),
}

/// Second pass: rewrite `<a>` elements and give headings their ids.
struct Rewriter<'a> {
    rewrites: &'a [Rewrite],
    heading_ids: &'a [String],
    anchors: usize,
    headings: usize,
    open: Vec<usize>,
}

impl ElementRewriter for Rewriter<'_> {
    fn wants(&self, name: &str) -> bool {
        name == "a" || is_heading(name)
    }

    fn start(&mut self, element: &ElementStart) -> Option<String> {
        if is_heading(&element.name) {
            let id = self.heading_ids.get(self.headings)?;
            self.headings += 1;
            let mut attributes: Vec<(String, String)> = element
                .attributes
                .iter()
                .filter(|(key, _)| key != "id")
                .cloned()
                .collect();
            attributes.insert(0, ("id".to_owned(), id.clone()));
            return Some(ElementStart::markup(&element.name, &attributes));
        }
        let index = self.anchors;
        self.anchors += 1;
        if !element.self_closing {
            self.open.push(index);
        }
        match self.rewrites.get(index)? {
            Rewrite::Keep => None,
            Rewrite::Cite(attributes) => Some(ElementStart::markup("bc-cite", attributes)),
            Rewrite::File(attributes) => Some(ElementStart::markup("bc-file", attributes)),
            Rewrite::Link(attributes) | Rewrite::Broken(attributes) => {
                Some(ElementStart::markup("a", attributes))
            }
        }
    }

    fn end(&mut self, name: &str) -> Option<String> {
        if name != "a" {
            return None;
        }
        let index = self.open.pop()?;
        match self.rewrites.get(index)? {
            Rewrite::Cite(_) => Some("</bc-cite>".to_owned()),
            Rewrite::File(_) => Some("</bc-file>".to_owned()),
            Rewrite::Broken(_) => Some(" ⚠</a>".to_owned()),
            Rewrite::Keep | Rewrite::Link(_) => None,
        }
    }
}

/// The attributes of the `<a>` `element` kept on what it becomes (everything but `href`).
fn kept_attributes(anchor_attributes: &[(String, String)]) -> Vec<(String, String)> {
    anchor_attributes
        .iter()
        .filter(|(key, _)| !matches!(key.as_str(), "href" | "data-quote"))
        .cloned()
        .collect()
}

/// Attribute lists of every `<a>` of `html`, in document order (a third, cheap pass keeps the
/// scan free of attribute copies it rarely needs).
fn anchor_attributes(html: &str) -> Vec<Vec<(String, String)>> {
    struct Attributes(Vec<Vec<(String, String)>>);
    impl ElementRewriter for Attributes {
        fn wants(&self, name: &str) -> bool {
            name == "a"
        }
        fn start(&mut self, element: &ElementStart) -> Option<String> {
            self.0.push(element.attributes.clone());
            None
        }
    }
    let mut attributes = Attributes(Vec::new());
    let _ = rewrite_elements(html, &mut attributes);
    attributes.0
}

const fn side_name(side: ReviewLineSide) -> &'static str {
    match side {
        ReviewLineSide::New => "new",
        ReviewLineSide::Old => "old",
    }
}

/// A page's body with its links and headings rewritten, its parts' ids and titles in order,
/// and its broken links.
struct PageBody {
    body: String,
    headings: Vec<(String, String)>,
    title: Option<String>,
    broken: Vec<BrokenLink>,
}

/// What one page's links resolve against, and the budgets they share with the version.
struct Links<'a> {
    reader: &'a dyn CitationReader,
    context: &'a LinkContext,
    page: &'a PageInput,
    sections: &'a BTreeMap<String, String>,
    cite_budget: &'a mut usize,
    unchecked: &'a mut usize,
    broken: Vec<BrokenLink>,
}

impl Links<'_> {
    /// What the `<a>` `anchor` (with its other attributes `kept`) becomes.
    fn rewrite(&mut self, anchor: &Anchor, mut kept: Vec<(String, String)>) -> Rewrite {
        let Some(href) = anchor.href.as_deref() else {
            return Rewrite::Keep;
        };
        let link = |kind: &str, target: String, mut kept: Vec<(String, String)>| {
            kept.insert(0, ("href".to_owned(), target));
            kept.push((LINK_KIND_ATTRIBUTE.to_owned(), kind.to_owned()));
            kept.push(("data-href".to_owned(), href.to_owned()));
            Rewrite::Link(kept)
        };
        match links::resolve(self.reader, self.context, &parse_href(href)) {
            Resolution::Keep => Rewrite::Keep,
            Resolution::Cite { mut request, .. } => {
                if *self.cite_budget == 0 {
                    *self.unchecked += 1;
                    return Rewrite::Keep;
                }
                *self.cite_budget -= 1;
                // A short code mention (`fetch`) names something; it is not an excerpt.
                request.quote = anchor.quote.clone().or_else(|| {
                    let code = anchor.code.trim();
                    (code.chars().filter(|c| !c.is_whitespace()).count() >= MIN_EXCERPT_CHARS)
                        .then(|| code.to_owned())
                });
                request.quote = request.quote.filter(|quote| !quote.trim().is_empty());
                let mut cite = vec![
                    ("file".to_owned(), request.path),
                    (
                        "lines".to_owned(),
                        format!("{}-{}", request.start_line, request.end_line),
                    ),
                    ("side".to_owned(), side_name(request.side).to_owned()),
                ];
                cite.extend(request.source.map(|source| ("source".to_owned(), source)));
                cite.extend(request.quote.map(|quote| ("quote".to_owned(), quote)));
                cite.append(&mut kept);
                cite.push(("data-href".to_owned(), href.to_owned()));
                Rewrite::Cite(cite)
            }
            Resolution::File { path, .. } => {
                let mut file = vec![("path".to_owned(), path)];
                file.append(&mut kept);
                file.push(("data-href".to_owned(), href.to_owned()));
                Rewrite::File(file)
            }
            Resolution::Layer { number, source_id } => {
                link("layer", layer_href(number, &source_id), kept)
            }
            Resolution::Page { page_id, anchor } => {
                let section = self.sections.get(&page_id).cloned().unwrap_or_default();
                link("page", section_href(&section, anchor.as_deref()), kept)
            }
            Resolution::Anchor(anchor) => link(
                "anchor",
                section_href(&self.page.section_id, Some(&anchor)),
                kept,
            ),
            Resolution::Broken { code, message } => {
                self.broken.push(BrokenLink {
                    page_id: self.page.page_id.clone(),
                    href: href.to_owned(),
                    code: code.to_owned(),
                    message: message.clone(),
                });
                let class = kept
                    .iter()
                    .position(|(key, _)| key == "class")
                    .map(|position| kept.remove(position).1)
                    .map_or_else(
                        || BROKEN_CLASS.to_owned(),
                        |class| format!("{class} {BROKEN_CLASS}"),
                    );
                kept.retain(|(key, _)| key != "title");
                kept.insert(0, ("href".to_owned(), href.to_owned()));
                kept.push(("class".to_owned(), class));
                kept.push(("title".to_owned(), format!("broken link: {message}")));
                kept.push(("data-bc-broken".to_owned(), code.to_owned()));
                Rewrite::Broken(kept)
            }
        }
    }
}

/// Each heading's id (its own when usable, else one from its text, made unique) and title.
fn heading_ids(headings: &[Heading]) -> Vec<(String, String)> {
    let mut used = BTreeSet::new();
    headings
        .iter()
        .map(|heading| {
            let title = heading
                .text
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let base = heading
                .id
                .as_deref()
                .filter(|id| usable_id(id))
                .map_or_else(|| slug(&title), str::to_owned);
            let mut id = base.clone();
            let mut next = 2;
            while !used.insert(id.clone()) {
                id = format!("{base}-{next}");
                next += 1;
            }
            (id, title)
        })
        .collect()
}

fn rewrite_page(mut links: Links<'_>) -> PageBody {
    let page = links.page;
    let mut scan = Scan::default();
    let _ = rewrite_elements(&page.html, &mut scan);
    let attributes = anchor_attributes(&page.html);
    let rewrites: Vec<Rewrite> = scan
        .anchors
        .iter()
        .enumerate()
        .map(|(index, anchor)| {
            let kept = kept_attributes(attributes.get(index).map_or(&[], Vec::as_slice));
            links.rewrite(anchor, kept)
        })
        .collect();
    let headings = heading_ids(&scan.headings);
    let ids: Vec<String> = headings.iter().map(|(id, _)| id.clone()).collect();
    let mut pass = Rewriter {
        rewrites: &rewrites,
        heading_ids: &ids,
        anchors: 0,
        headings: 0,
        open: Vec::new(),
    };
    let body = rewrite_elements(&page.html, &mut pass);
    let title = page
        .title
        .clone()
        .or(scan.title)
        .map(|title| title.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|title| !title.is_empty())
        .or_else(|| headings.first().map(|(_, title)| title.clone()));
    PageBody {
        body,
        headings,
        title,
        broken: links.broken,
    }
}

/// The parts of a stored page body: each heading with the citations up to the next one.
fn heading_parts(body: &str, headings: &[(String, String)]) -> Vec<SectionPart> {
    struct Parts<'h> {
        headings: &'h [(String, String)],
        parts: Vec<SectionPart>,
    }
    impl ElementRewriter for Parts<'_> {
        fn wants(&self, name: &str) -> bool {
            name == "bc-cite" || is_heading(name)
        }
        fn start(&mut self, element: &ElementStart) -> Option<String> {
            if is_heading(&element.name) {
                let id = element.attribute("id").unwrap_or_default();
                let title = self
                    .headings
                    .iter()
                    .find(|(known, _)| known == id)
                    .map_or_else(|| id.to_owned(), |(_, title)| title.clone());
                self.parts.push(SectionPart {
                    id: id.to_owned(),
                    title,
                    citations: Vec::new(),
                });
            } else if let (Some(part), Some(reference)) =
                (self.parts.last_mut(), element.attribute("ref"))
                && !part.citations.iter().any(|known| known == reference)
            {
                part.citations.push(reference.to_owned());
            }
            None
        }
    }
    let mut parts = Parts {
        headings,
        parts: Vec::new(),
    };
    let _ = rewrite_elements(body, &mut parts);
    parts.parts.retain(|part| !part.id.is_empty());
    parts.parts
}

/// The body shown for a page too large for a guide section.
fn oversized_notice(page: &PageInput, bytes: usize) -> String {
    format!(
        "<p>This page ({} KiB) is larger than a guide section holds. Open it in the browser \
         view, or from the conversation that wrote it (page <code>{}</code>).</p>",
        bytes / 1024,
        page.page_id
    )
}

/// The `<meta>` name a page states its place in the guide with
/// (`<meta name="guide-order" content="2">`).
pub const ORDER_META: &str = "guide-order";

/// The place `html` states for its page in the guide ([`ORDER_META`]), when it states one.
#[must_use]
pub fn page_order(html: &str) -> Option<i64> {
    struct Order(Option<i64>);
    impl ElementRewriter for Order {
        fn wants(&self, name: &str) -> bool {
            name == "meta"
        }
        fn start(&mut self, element: &ElementStart) -> Option<String> {
            if self.0.is_none()
                && element
                    .attribute("name")
                    .is_some_and(|name| name.trim().eq_ignore_ascii_case(ORDER_META))
            {
                self.0 = element
                    .attribute("content")
                    .and_then(|content| content.trim().parse().ok());
            }
            None
        }
    }
    let mut order = Order(None);
    let _ = rewrite_elements(html, &mut order);
    order.0
}

/// Put `pages` (in attachment order) in reading order: pages stating a place
/// ([`page_order`]) by it, then the others in attachment order.
pub fn order_pages(pages: &mut [PageInput]) {
    pages.sort_by_cached_key(|page| page_order(&page.html).map_or((1, 0), |order| (0, order)));
}

/// Build `pages` (in order) into one section each, resolving their links against the review
/// `reader` reads.
#[must_use]
pub fn build(
    reader: &dyn CitationReader,
    context: &LinkContext,
    pages: &[PageInput],
    now_ms: u64,
) -> PagesDocument {
    let mut context = context.clone();
    context
        .pages
        .extend(pages.iter().map(|page| page.page_id.clone()));
    let sections: BTreeMap<String, String> = pages
        .iter()
        .map(|page| (page.page_id.clone(), page.section_id.clone()))
        .collect();
    let mut document = PagesDocument::default();
    let mut budget = MAX_GUIDE_CITATIONS;
    let mut bodies = 0_usize;
    let mut version = GuideVersion {
        guide_id: String::new(),
        version: 1,
        schema_version: bcode_code_review_models::REVIEW_GUIDE_SCHEMA_VERSION,
        heads: BTreeMap::new(),
        based_on: None,
        origin: bcode_code_review_models::GuideOrigin::default(),
        status: bcode_code_review_models::GuideStatus::Generating,
        generation: None,
        outline: Vec::new(),
        citations: BTreeMap::new(),
        retired_sections: Vec::new(),
        created_at_ms: now_ms,
        updated_at_ms: now_ms,
    };
    let writer = Writer {
        mode: &GrantMode::Restructure,
        session_id: None,
        now_ms,
    };
    for page in pages {
        let mut rewritten = rewrite_page(Links {
            reader,
            context: &context,
            page,
            sections: &sections,
            cite_budget: &mut budget,
            unchecked: &mut document.unchecked,
            broken: Vec::new(),
        });
        let fits = rewritten.body.len() <= MAX_GUIDE_PAGE_BODY_BYTES
            && bodies + rewritten.body.len() <= MAX_BODIES_BYTES;
        if !fits {
            rewritten.body = oversized_notice(page, rewritten.body.len());
            rewritten.headings.clear();
        }
        bodies += rewritten.body.len();
        let op = GuideOp::PutSection(SectionWrite {
            id: page.section_id.clone(),
            kind: Some("topic".to_owned()),
            key: Some(GUIDE_PAGE_SECTION_KEY.to_owned()),
            title: Some(
                rewritten
                    .title
                    .clone()
                    .unwrap_or_else(|| page.page_id.clone()),
            ),
            body: Some(rewritten.body),
            body_format: Some("html".to_owned()),
            ..SectionWrite::default()
        });
        let ops = [op];
        let checks = check_citations(reader, &write::batch_citations(&ops), now_ms);
        if let Err(errors) = write::apply(&mut version, &ops, &checks, &writer) {
            // A page the write path refuses (an element naming nothing) still shows, as text.
            let message = errors
                .iter()
                .map(|error| error.message.clone())
                .collect::<Vec<_>>()
                .join("; ");
            let fallback = GuideOp::PutSection(SectionWrite {
                id: page.section_id.clone(),
                kind: Some("topic".to_owned()),
                key: Some(GUIDE_PAGE_SECTION_KEY.to_owned()),
                title: Some(rewritten.title.unwrap_or_else(|| page.page_id.clone())),
                body: Some(format!(
                    "<p>This page could not be attached: {}</p>",
                    escape_text(&message)
                )),
                body_format: Some("html".to_owned()),
                ..SectionWrite::default()
            });
            let _ = write::apply(&mut version, &[fallback], &[], &writer);
            continue;
        }
        if let Some(section) = version
            .outline
            .iter_mut()
            .find(|section| section.id == page.section_id)
            && section.parts.is_empty()
        {
            section.parts = heading_parts(&section.body, &rewritten.headings);
        }
        document.broken.append(&mut rewritten.broken);
    }
    document.outline = version.outline;
    document.citations = version.citations;
    document
}

fn escape_text(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// `html` with its review links made to work in a browser.
///
/// `html` is a rendered page section of a guide served or exported whole. A layer link becomes its pull request's web address (from
/// `repositories`, web addresses of the review's repositories by source id; any of them when
/// the layer's own is unknown), and a link to a page or heading becomes an anchor of the same
/// document (`#<heading id>`, or `#section-<id>` for a whole page).
#[must_use]
pub fn browser_links(html: &str, repositories: &BTreeMap<String, String>) -> String {
    struct Links<'r> {
        repositories: &'r BTreeMap<String, String>,
    }
    impl ElementRewriter for Links<'_> {
        fn wants(&self, name: &str) -> bool {
            name == "a"
        }
        fn start(&mut self, element: &ElementStart) -> Option<String> {
            let href = element.attribute("href")?;
            let target = if let Some((number, source)) = layer_of_href(href) {
                let repository = source
                    .and_then(|source| self.repositories.get(&source))
                    .or_else(|| self.repositories.values().next());
                repository.map_or_else(
                    || format!("#pr-{number}"),
                    |repository| format!("{}/pull/{number}", repository.trim_end_matches('/')),
                )
            } else if let Some((section, anchor)) = section_of_href(href) {
                anchor.map_or_else(
                    || format!("#section-{section}"),
                    |anchor| format!("#{anchor}"),
                )
            } else {
                return None;
            };
            let attributes: Vec<(String, String)> = element
                .attributes
                .iter()
                .map(|(key, value)| {
                    if key == "href" {
                        (key.clone(), target.clone())
                    } else {
                        (key.clone(), value.clone())
                    }
                })
                .collect();
            Some(ElementStart::markup("a", &attributes))
        }
    }
    if !html.contains("bcode://") {
        return html.to_owned();
    }
    rewrite_elements(html, &mut Links { repositories })
}

/// Review links of a stored page body that are not citations: resolved navigation links
/// (`bc-file`, layer, page and anchor links) and broken ones.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OtherLinks {
    /// Resolved links that are not citations.
    pub resolved: usize,
    /// Broken links that are not citations.
    pub broken: usize,
}

/// Count the [`OtherLinks`] of a stored page body.
#[must_use]
pub fn other_links(body: &str) -> OtherLinks {
    struct Count(OtherLinks);
    impl ElementRewriter for Count {
        fn wants(&self, name: &str) -> bool {
            name == "a" || name == "bc-file"
        }
        fn start(&mut self, element: &ElementStart) -> Option<String> {
            if element.name == "bc-file" || element.attribute(LINK_KIND_ATTRIBUTE).is_some() {
                self.0.resolved += 1;
            } else if element.attribute("data-bc-broken").is_some() {
                self.0.broken += 1;
            }
            None
        }
    }
    let mut count = Count(OtherLinks::default());
    let _ = rewrite_elements(body, &mut count);
    count.0
}

#[cfg(test)]
mod tests;
