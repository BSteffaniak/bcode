//! HTML section bodies and the bridge elements guide writers use in them.
//!
//! * `<bc-cite ref="c3">text</bc-cite>` cites a citation of the guide by id; `ref="2"` names the
//!   second citation of the same operation's `citations` list.
//! * `<bc-cite file="src/a.rs" lines="10-20" side="new" quote="...">text</bc-cite>` is an inline
//!   citation: it is checked with the write's other inline citations, stored in the version's
//!   citations, and rewritten to `ref` its id. Unverified citations are kept and marked.
//! * `<bc-file path="src/a.rs" line="10">text</bc-file>` links a file and line.
//! * `<bc-section id="overview" title="Overview">...</bc-section>` marks a part of the body: an
//!   outline entry under its section, whose citations are the ones inside it.
//!
//! At write time [`resolve`] turns a body into its stored form (every citation a `ref`, every
//! part an id and a title) and lists its citations and parts. [`render`] turns a stored body into
//! plain HTML for a renderer: citations become links with their badges, file references become
//! `bcode://open` links, parts become `<section>` elements anchored by their ids.

use super::write::InlineCitation;
use bcode_code_review_models::{
    CitationRelationHint, CitationRequest, MAX_GUIDE_SECTION_PARTS, MAX_GUIDE_TITLE_BYTES,
    ReviewLineSide, SectionPart,
};
use bcode_page::html::{BridgeElement, BridgeRewriter, rewrite_bridge};
use std::fmt::Write as _;

/// A citation element.
pub const CITE: &str = "bc-cite";
/// A file link element.
pub const FILE: &str = "bc-file";
/// A part element.
pub const SECTION: &str = "bc-section";

/// Longest part id, in bytes.
const MAX_PART_ID_BYTES: usize = 64;

/// Attributes of a citation element that say what it cites; every other attribute (`class`,
/// `title`, ...) is kept on the stored element.
const CITE_ATTRIBUTES: [&str; 14] = [
    "ref", "id", "file", "path", "lines", "line", "start", "end", "side", "quote", "symbol",
    "source", "layer", "relation",
];

/// What a `<bc-cite>` element names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CiteElement {
    /// A citation of the guide, by id.
    Id(String),
    /// The position (from 1) of a citation in the same operation's `citations` list.
    Position(usize),
    /// A citation to check and store.
    Inline(InlineCitation),
    /// Not a citation, and why.
    Invalid(String),
}

fn parse_line(value: &str) -> Option<u32> {
    value.trim().parse::<u32>().ok().filter(|line| *line > 0)
}

/// The cited lines: `lines="10-20"` (or `"10"`, `"10..20"`), `line="10"`, or `start`/`end`.
fn cited_lines(element: &BridgeElement) -> Result<(u32, u32), String> {
    if let Some(lines) = element.attribute("lines") {
        let (start, end) = lines
            .split_once("..")
            .or_else(|| lines.split_once('-'))
            .or_else(|| lines.split_once(':'))
            .unwrap_or((lines, lines));
        return match (parse_line(start), parse_line(end)) {
            (Some(start), Some(end)) => Ok((start, end)),
            _ => Err(format!(
                "lines=\"{lines}\" is not a line range; write lines=\"10-20\" (1-based, inclusive)"
            )),
        };
    }
    let start = element
        .attribute("start")
        .or_else(|| element.attribute("line"));
    let end = element.attribute("end").or(start);
    match (start.and_then(parse_line), end.and_then(parse_line)) {
        (Some(start), Some(end)) => Ok((start, end)),
        _ => Err("an inline bc-cite needs lines=\"10-20\" (or line=\"10\")".to_owned()),
    }
}

/// What the `<bc-cite>` `element` names.
#[must_use]
pub fn cite_element(element: &BridgeElement) -> CiteElement {
    if let Some(reference) = element.attribute("ref") {
        return reference.parse::<usize>().map_or_else(
            |_| CiteElement::Id(reference.to_owned()),
            CiteElement::Position,
        );
    }
    let Some(path) = element
        .attribute("file")
        .or_else(|| element.attribute("path"))
    else {
        return CiteElement::Invalid(
            "a bc-cite needs ref=\"c3\" (a citation id), or file and lines (an inline citation)"
                .to_owned(),
        );
    };
    let (start_line, end_line) = match cited_lines(element) {
        Ok(lines) => lines,
        Err(message) => return CiteElement::Invalid(message),
    };
    let side = match element.attribute("side").map(str::to_ascii_lowercase) {
        None => ReviewLineSide::New,
        Some(side) if side == "new" => ReviewLineSide::New,
        Some(side) if side == "old" => ReviewLineSide::Old,
        Some(side) => {
            return CiteElement::Invalid(format!("side=\"{side}\" is not new or old"));
        }
    };
    let relation_hint = match element.attribute("relation").map(str::to_ascii_lowercase) {
        None => None,
        Some(relation) if relation == "diff" => Some(CitationRelationHint::Diff),
        Some(relation) if relation == "context" => Some(CitationRelationHint::Context),
        Some(relation) => {
            return CiteElement::Invalid(format!("relation=\"{relation}\" is not diff or context"));
        }
    };
    let text = |name: &str| element.attribute(name).map(str::to_owned);
    CiteElement::Inline(InlineCitation {
        id: text("id"),
        request: CitationRequest {
            source: text("source"),
            layer: text("layer"),
            path: path.to_owned(),
            side,
            start_line,
            end_line,
            quote: element.attributes.get("quote").cloned(),
            symbol: text("symbol"),
            relation_hint,
        },
    })
}

/// Whether a body of unknown format may hold citation elements (so a write checks its inline
/// citations before the section's format is known).
#[must_use]
pub fn mentions_citations(body: &str) -> bool {
    body.to_ascii_lowercase().contains("<bc-cite")
}

/// A part found by [`scan`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScannedPart {
    /// Its id, when given.
    pub id: Option<String>,
    /// Its title, when given.
    pub title: Option<String>,
    /// Positions in [`HtmlScan::cites`] of the citations inside it.
    pub cites: Vec<usize>,
}

/// The bridge elements of an HTML body, in document order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HtmlScan {
    /// Citation elements.
    pub cites: Vec<CiteElement>,
    /// Part elements.
    pub parts: Vec<ScannedPart>,
    /// Paths file links name.
    pub files: Vec<String>,
}

#[derive(Default)]
struct Scanner {
    scan: HtmlScan,
    open_parts: Vec<usize>,
}

impl BridgeRewriter for Scanner {
    fn start(&mut self, element: &BridgeElement) -> Option<String> {
        match element.name.as_str() {
            CITE => {
                let index = self.scan.cites.len();
                self.scan.cites.push(cite_element(element));
                for &part in &self.open_parts {
                    self.scan.parts[part].cites.push(index);
                }
            }
            FILE => {
                if let Some(path) = element
                    .attribute("path")
                    .or_else(|| element.attribute("file"))
                {
                    self.scan.files.push(path.to_owned());
                }
            }
            SECTION => {
                self.open_parts.push(self.scan.parts.len());
                self.scan.parts.push(ScannedPart {
                    id: element.attribute("id").map(str::to_owned),
                    title: element.attribute("title").map(str::to_owned),
                    cites: Vec::new(),
                });
            }
            _ => {}
        }
        None
    }

    fn end(&mut self, element: &BridgeElement) -> Option<String> {
        if element.name == SECTION {
            self.open_parts.pop();
        }
        None
    }
}

/// The bridge elements of `body`.
#[must_use]
pub fn scan(body: &str) -> HtmlScan {
    let mut scanner = Scanner::default();
    let _ = rewrite_bridge(body, &mut scanner);
    scanner.scan
}

/// The inline citations of `body`, in document order.
#[must_use]
pub fn inline_requests(body: &str) -> Vec<CitationRequest> {
    scan(body)
        .cites
        .into_iter()
        .filter_map(|cite| match cite {
            CiteElement::Inline(inline) => Some(inline.request),
            _ => None,
        })
        .collect()
}

/// The citation ids `body` names (`ref` ids, not positions), first use first.
#[must_use]
pub fn named_ids(body: &str) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for cite in scan(body).cites {
        if let CiteElement::Id(id) = cite
            && !ids.contains(&id)
        {
            ids.push(id);
        }
    }
    ids
}

/// A stored HTML body.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedBody {
    /// The body with every resolved citation a `ref` and every part an id and a title.
    pub body: String,
    /// Citation ids the body cites, first use first.
    pub citations: Vec<String>,
    /// Its parts, in document order.
    pub parts: Vec<SectionPart>,
}

fn escape_attribute(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
}

/// `<name a="..." ...>` with `first` attributes, then `element`'s attributes not in `skip`.
fn start_tag(name: &str, first: &[(&str, &str)], element: &BridgeElement, skip: &[&str]) -> String {
    let mut out = format!("<{name}");
    let mut attribute = |key: &str, value: &str| {
        out.push(' ');
        out.push_str(key);
        out.push_str("=\"");
        out.push_str(&escape_attribute(value));
        out.push('"');
    };
    for (key, value) in first {
        attribute(key, value);
    }
    for (key, value) in &element.attributes {
        if !skip.contains(&key.as_str()) && !first.iter().any(|(first, _)| first == key) {
            attribute(key, value);
        }
    }
    out.push('>');
    out
}

fn valid_part_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_PART_ID_BYTES
        && id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "._-".contains(character))
}

/// Resolves citations while rewriting a body to its stored form.
struct Resolver<'f> {
    resolve: &'f mut dyn FnMut(&CiteElement) -> Result<Option<String>, String>,
    out: ResolvedBody,
    open_parts: Vec<usize>,
    error: Option<String>,
    cites: usize,
}

impl Resolver<'_> {
    fn fail(&mut self, message: String) {
        if self.error.is_none() {
            self.error = Some(message);
        }
    }

    fn cite(&mut self, element: &BridgeElement) -> Option<String> {
        self.cites += 1;
        let cite = cite_element(element);
        if let CiteElement::Invalid(why) = &cite {
            let why = why.clone();
            self.fail(format!("bc-cite {} of the body: {why}", self.cites));
            return None;
        }
        match (self.resolve)(&cite) {
            Ok(Some(id)) => {
                if !self.out.citations.contains(&id) {
                    self.out.citations.push(id.clone());
                }
                for &part in &self.open_parts {
                    let cited = &mut self.out.parts[part].citations;
                    if !cited.contains(&id) {
                        cited.push(id.clone());
                    }
                }
                Some(start_tag(CITE, &[("ref", &id)], element, &CITE_ATTRIBUTES))
            }
            // Unresolved citations stay as written; lint names them and renderers show their
            // text.
            Ok(None) => None,
            Err(message) => {
                self.fail(message);
                None
            }
        }
    }

    fn part(&mut self, element: &BridgeElement) -> String {
        let index = self.out.parts.len();
        if index >= MAX_GUIDE_SECTION_PARTS {
            self.fail(format!(
                "the body has more than {MAX_GUIDE_SECTION_PARTS} bc-section elements"
            ));
        }
        let id = match element.attribute("id") {
            Some(id) if valid_part_id(id) => id.to_owned(),
            Some(id) => {
                self.fail(format!(
                    "bc-section id=\"{id}\" must be 1 to {MAX_PART_ID_BYTES} letters, digits, '.', '_' or '-'"
                ));
                id.to_owned()
            }
            None => {
                let mut next = index + 1;
                loop {
                    let candidate = format!("part-{next}");
                    if !self.out.parts.iter().any(|part| part.id == candidate) {
                        break candidate;
                    }
                    next += 1;
                }
            }
        };
        if self.out.parts.iter().any(|part| part.id == id) {
            self.fail(format!(
                "two bc-section elements have id=\"{id}\"; give each part its own id"
            ));
        }
        let title = element.attribute("title").unwrap_or(&id).to_owned();
        if title.len() > MAX_GUIDE_TITLE_BYTES {
            self.fail(format!(
                "the title of bc-section {id} is longer than {MAX_GUIDE_TITLE_BYTES} bytes"
            ));
        }
        let markup = start_tag(
            SECTION,
            &[("id", &id), ("title", &title)],
            element,
            &["id", "title"],
        );
        self.open_parts.push(index);
        self.out.parts.push(SectionPart {
            id,
            title,
            citations: Vec::new(),
        });
        markup
    }
}

impl BridgeRewriter for Resolver<'_> {
    fn start(&mut self, element: &BridgeElement) -> Option<String> {
        match element.name.as_str() {
            CITE => self.cite(element),
            SECTION => Some(self.part(element)),
            _ => None,
        }
    }

    fn end(&mut self, element: &BridgeElement) -> Option<String> {
        if element.name == SECTION {
            self.open_parts.pop();
        }
        None
    }
}

/// `body` in its stored form, its citations resolved by `resolve` in document order.
///
/// `resolve` gets every citation element and answers the id it stores (`Ok(Some)`), `Ok(None)`
/// to keep it as written (an id the guide does not have; lint reports it), or a refusal. Parts
/// without an id get `part-<n>`, and without a title their id. The body is then sanitized as a
/// page is (no `<base>`, refresh or disallowed URL schemes).
///
/// # Errors
///
/// * The first problem: a citation element that names nothing, a refusal from `resolve`, or
///   a part with an invalid or repeated id or an overlong title, or too many parts.
pub fn resolve(
    body: &str,
    resolve: &mut dyn FnMut(&CiteElement) -> Result<Option<String>, String>,
) -> Result<ResolvedBody, String> {
    let mut resolver = Resolver {
        resolve,
        out: ResolvedBody::default(),
        open_parts: Vec::new(),
        error: None,
        cites: 0,
    };
    let rewritten = rewrite_bridge(body, &mut resolver);
    if let Some(error) = resolver.error {
        return Err(error);
    }
    let (sanitized, _) = bcode_page::html::sanitize(&rewritten);
    let mut out = resolver.out;
    out.body = sanitized;
    Ok(out)
}

/// The citation ids a stored HTML body names in its citation elements (resolved or not), first
/// use first.
#[must_use]
pub fn body_citation_ids(body: &str) -> Vec<String> {
    named_ids(body)
}

/// How [`render`] links a citation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CiteLinks {
    /// `bcode://cite?id=<id>`, which the review app follows to the cited lines.
    Bcode,
    /// `#cite-<id>`, an anchor of the same document (a guide served or exported whole).
    Anchor,
}

/// The `bcode://` target of citation `id`.
#[must_use]
pub fn cite_href(id: &str) -> String {
    format!("bcode://cite?id={}", url_component(id))
}

/// The citation id a `bcode://cite?id=<id>` link names.
#[must_use]
pub fn cite_of_href(href: &str) -> Option<String> {
    let query = href.trim().strip_prefix("bcode://cite?")?;
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix("id="))
        .map(decode_component)
        .filter(|id| !id.is_empty())
}

/// The `bcode://open` target of a file and line.
#[must_use]
pub fn file_href(path: &str, line: Option<u32>) -> String {
    let mut href = format!("bcode://open?file={}", url_component(path));
    if let Some(line) = line {
        let _ = write!(href, "&line={line}");
    }
    href
}

/// The file and line a `bcode://open?file=<path>&line=<n>` link names.
#[must_use]
pub fn file_of_href(href: &str) -> Option<(String, Option<u32>)> {
    let query = href.trim().strip_prefix("bcode://open?")?;
    let mut file = None;
    let mut line = None;
    for pair in query.split('&') {
        if let Some(value) = pair.strip_prefix("file=") {
            file = Some(decode_component(value));
        } else if let Some(value) = pair.strip_prefix("line=") {
            line = parse_line(value);
        }
    }
    file.filter(|file| !file.is_empty())
        .map(|file| (file, line))
}

fn url_component(text: &str) -> String {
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

fn decode_component(text: &str) -> String {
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
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn escape_text(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// What [`render`] shows a citation as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CiteBadge {
    /// The badge text after the citation's own text (`[3]✓`).
    pub text: String,
    /// A class naming how it checked out (`verified`, `unverified`, `problem`).
    pub class: &'static str,
}

struct Renderer<'f> {
    badge: &'f dyn Fn(&str) -> Option<CiteBadge>,
    links: CiteLinks,
    components: bcode_page::components::Components,
    /// Per open citation element: the badge markup its end appends, and whether it had text.
    open_cites: Vec<(String, bool)>,
    /// Per open file element: the default text its end writes when it had none.
    open_files: Vec<(String, bool)>,
}

impl BridgeRewriter for Renderer<'_> {
    fn start(&mut self, element: &BridgeElement) -> Option<String> {
        if let Some(markup) = self.components.start(element) {
            return Some(markup);
        }
        match element.name.as_str() {
            CITE => {
                let id = element
                    .attribute("ref")
                    .filter(|id| id.parse::<usize>().is_err());
                let Some((id, badge)) = id.and_then(|id| (self.badge)(id).map(|b| (id, b))) else {
                    self.open_cites.push((String::new(), true));
                    return Some("<span class=\"bc-cite bc-unresolved\">".to_owned());
                };
                let href = match self.links {
                    CiteLinks::Bcode => cite_href(id),
                    CiteLinks::Anchor => format!("#cite-{}", url_component(id)),
                };
                self.open_cites
                    .push((format!(" {}", escape_text(&badge.text)), false));
                Some(format!(
                    "<a class=\"bc-cite bc-{}\" href=\"{}\">",
                    badge.class,
                    escape_attribute(&href)
                ))
            }
            FILE => {
                let path = element
                    .attribute("path")
                    .or_else(|| element.attribute("file"));
                let Some(path) = path else {
                    self.open_files.push((String::new(), true));
                    return Some("<span class=\"bc-file\">".to_owned());
                };
                let line = element.attribute("line").and_then(parse_line);
                let label = line.map_or_else(|| path.to_owned(), |line| format!("{path}:{line}"));
                self.open_files.push((escape_text(&label), false));
                Some(match self.links {
                    CiteLinks::Bcode => format!(
                        "<a class=\"bc-file\" href=\"{}\">",
                        escape_attribute(&file_href(path, line))
                    ),
                    // A browser cannot open review files: the place is named instead.
                    CiteLinks::Anchor => format!(
                        "<a class=\"bc-file\" title=\"{}\">",
                        escape_attribute(&label)
                    ),
                })
            }
            SECTION => {
                let id = element.attribute("id").unwrap_or_default();
                Some(format!(
                    "<section class=\"bc-section\" id=\"{}\">",
                    escape_attribute(id)
                ))
            }
            _ => None,
        }
    }

    fn end(&mut self, element: &BridgeElement) -> Option<String> {
        if let Some(markup) = self.components.end(element) {
            return Some(markup);
        }
        match element.name.as_str() {
            CITE => {
                let (badge, had_text) = self.open_cites.pop().unwrap_or_default();
                let badge = if had_text {
                    badge
                } else {
                    badge.trim_start().to_owned()
                };
                Some(if badge.is_empty() {
                    "</span>".to_owned()
                } else {
                    format!("{badge}</a>")
                })
            }
            FILE => {
                let (label, had_text) = self.open_files.pop().unwrap_or_default();
                Some(if label.is_empty() {
                    "</span>".to_owned()
                } else if had_text {
                    "</a>".to_owned()
                } else {
                    format!("{label}</a>")
                })
            }
            SECTION => Some("</section>".to_owned()),
            _ => None,
        }
    }

    fn text(&mut self, inside: Option<&BridgeElement>, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        match inside.map(|element| element.name.as_str()) {
            Some(CITE) => {
                if let Some(open) = self.open_cites.last_mut() {
                    open.1 = true;
                }
            }
            Some(FILE) => {
                if let Some(open) = self.open_files.last_mut() {
                    open.1 = true;
                }
            }
            _ => {}
        }
    }
}

/// A stored HTML body as plain HTML for a renderer.
///
/// A citation `badge` knows becomes a link (see [`CiteLinks`]) holding its text and badge; one
/// it does not know shows its text. A file link becomes a `bcode://open` link (its text, or
/// `path:line`); in a page served whole it names its place instead. A part becomes `<section
/// id="<part id>">`, so renderers can scroll to it. Visual components (`<bc-flow>`,
/// `<bc-before-after>`, ...) expand to plain HTML ([`bcode_page::components`]).
#[must_use]
pub fn render(body: &str, badge: &dyn Fn(&str) -> Option<CiteBadge>, links: CiteLinks) -> String {
    let mut renderer = Renderer {
        badge,
        links,
        components: bcode_page::components::Components::new(match links {
            CiteLinks::Bcode => bcode_page::components::ComponentLinks::Bcode,
            CiteLinks::Anchor => bcode_page::components::ComponentLinks::None,
        }),
        open_cites: Vec::new(),
        open_files: Vec::new(),
    };
    rewrite_bridge(body, &mut renderer)
}

struct TextTokens {
    /// Per open citation or file element: what its end appends, and whether it had text.
    open: Vec<(String, bool)>,
}

impl BridgeRewriter for TextTokens {
    fn start(&mut self, element: &BridgeElement) -> Option<String> {
        let tail = match element.name.as_str() {
            CITE => element
                .attribute("ref")
                .map(|id| format!(" [[{}]]", escape_text(id)))
                .unwrap_or_default(),
            FILE => element
                .attribute("path")
                .or_else(|| element.attribute("file"))
                .map(|path| {
                    let line = element.attribute("line").and_then(parse_line);
                    escape_text(
                        &line.map_or_else(|| path.to_owned(), |line| format!("{path}:{line}")),
                    )
                })
                .unwrap_or_default(),
            SECTION => return Some("<div>".to_owned()),
            _ => return None,
        };
        self.open.push((tail, false));
        Some("<span>".to_owned())
    }

    fn end(&mut self, element: &BridgeElement) -> Option<String> {
        match element.name.as_str() {
            CITE | FILE => {
                let (tail, had_text) = self.open.pop().unwrap_or_default();
                Some(match (element.name.as_str(), had_text) {
                    (FILE, true) if !tail.is_empty() => format!(" ({tail})</span>"),
                    (CITE, false) => format!("{}</span>", tail.trim_start()),
                    _ => format!("{tail}</span>"),
                })
            }
            SECTION => Some("</div>".to_owned()),
            _ => None,
        }
    }

    fn text(&mut self, inside: Option<&BridgeElement>, text: &str) {
        if inside.is_some_and(|element| matches!(element.name.as_str(), CITE | FILE))
            && !text.trim().is_empty()
            && let Some(open) = self.open.last_mut()
        {
            open.1 = true;
        }
    }
}

/// A stored HTML body as text for markdown: its visible text, one line per block, each
/// citation's text followed by its `[[id]]` token and each file link by its path and line.
#[must_use]
pub fn text_with_tokens(body: &str) -> String {
    let mut tokens = TextTokens { open: Vec::new() };
    let rewritten = rewrite_bridge(body, &mut tokens);
    bcode_page::html::document_text(&rewritten).text
}

#[cfg(test)]
mod tests;
