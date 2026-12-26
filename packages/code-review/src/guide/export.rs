//! Guide export: a version as markdown with numbered citations, or as one HTML page.
//!
//! Citations are numbered in order of first use. A citation of a pull request source at a commit
//! links to the forge's permalink (`https://github.com/<owner>/<repo>/blob/<sha>/<path>#L12-L40`);
//! others render as `path:12-40 @ <short sha>`. Verification is written out as text.
//!
//! In markdown, an HTML section body is written as its text: each citation's text with its
//! number, each file link with its path and line. As a page ([`render_html`]), markdown bodies
//! are rendered to HTML and HTML bodies are kept, every citation linking to its entry in the
//! page's citation list, which shows the cited lines' excerpt.

use super::html::{CiteBadge, CiteLinks};
use super::write::section_body_ids;
use bcode_code_review_models::{
    BodyFormat, Citation, CitationRelation, FindingKind, GuideVersion, ReviewLineSide,
    ReviewSource, ReviewSourceKind, RevisionRef, Section, SectionState, Verification,
};
use std::collections::BTreeMap;
use std::fmt::Write as _;

/// How citations link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LinkStyle {
    /// Forge permalinks where the source has a forge repository.
    #[default]
    Permalink,
    /// Repository-relative paths.
    Relative,
}

/// What an export includes and how it links.
#[derive(Debug, Clone, Default)]
pub struct ExportOptions<'a> {
    /// The guide's title.
    pub title: &'a str,
    /// Web addresses of the forge repositories of sources (`https://github.com/o/r`), by source
    /// id.
    pub repositories: BTreeMap<String, String>,
    /// How citations link.
    pub links: LinkStyle,
    /// Whether unverified citations are included.
    pub include_unverified: bool,
    /// Sections to export, with everything below them; every section when empty.
    pub sections: Vec<String>,
}

/// Web host of GitHub pull request sources.
const GITHUB_HOST: &str = "github.com";

/// Web addresses of the forge repositories of `sources` (GitHub pull requests, stack layers and
/// stacks), by source id, for [`ExportOptions::repositories`].
#[must_use]
pub fn forge_repositories(sources: &[ReviewSource]) -> BTreeMap<String, String> {
    sources
        .iter()
        .filter_map(|source| match &source.kind {
            ReviewSourceKind::PullRequest {
                provider,
                repository,
                ..
            }
            | ReviewSourceKind::StackLayer {
                provider,
                repository,
                ..
            }
            | ReviewSourceKind::Stack {
                provider,
                repository,
                ..
            } if provider == "github" => {
                // `owner/name` on github.com, `host/owner/name` elsewhere.
                let address = if repository.split('/').count() > 2 {
                    format!("https://{repository}")
                } else {
                    format!("https://{GITHUB_HOST}/{repository}")
                };
                Some((source.id.clone(), address))
            }
            _ => None,
        })
        .collect()
}

/// `version` as markdown.
#[must_use]
pub fn render_markdown(version: &GuideVersion, options: &ExportOptions<'_>) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# {} · v{}\n", options.title, version.version);
    if !version.heads.is_empty() {
        let heads: Vec<String> = version
            .heads
            .values()
            .map(|head| {
                head.head.commit_oid().map_or_else(
                    || format!("{} ({})", head.label, live_name(&head.head)),
                    |oid| format!("{} @ {}", head.label, short(oid)),
                )
            })
            .collect();
        let _ = writeln!(out, "_Pinned to {}._\n", heads.join(", "));
    }
    let mut numbers: BTreeMap<String, usize> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    let included = |id: &str| {
        version.citations.get(id).is_some_and(|citation| {
            options.include_unverified || citation.verification.is_verified()
        })
    };
    for (number, section) in chosen(&version.outline, &options.sections) {
        write_section(
            &mut out,
            section,
            &number,
            &included,
            &mut numbers,
            &mut order,
        );
    }
    if !order.is_empty() {
        out.push_str("## Citations\n\n");
        for (index, id) in order.iter().enumerate() {
            if let Some(citation) = version.citations.get(id) {
                let _ = writeln!(
                    out,
                    "{}. {} · {} · {} · {}",
                    index + 1,
                    location(citation, version, options),
                    side_name(citation.side),
                    relation_name(citation.relation),
                    verification_name(&citation.verification)
                );
            }
        }
    }
    out
}

/// The sections an export contains, each with its outline number, depth first: those `ids` name
/// with everything below them (each section once), or every section when `ids` is empty.
fn chosen<'a>(outline: &'a [Section], ids: &[String]) -> Vec<(Vec<usize>, &'a Section)> {
    fn walk<'a>(
        sections: &'a [Section],
        prefix: &[usize],
        taken: bool,
        ids: &[String],
        out: &mut Vec<(Vec<usize>, &'a Section)>,
    ) {
        for (index, section) in sections.iter().enumerate() {
            let mut number = prefix.to_vec();
            number.push(index + 1);
            let taken = taken || ids.contains(&section.id);
            if taken {
                out.push((number.clone(), section));
            }
            walk(&section.children, &number, taken, ids, out);
        }
    }
    let mut out = Vec::new();
    walk(outline, &[], ids.is_empty(), ids, &mut out);
    out
}

fn number_of(id: &str, numbers: &mut BTreeMap<String, usize>, order: &mut Vec<String>) -> usize {
    if let Some(number) = numbers.get(id) {
        return *number;
    }
    order.push(id.to_owned());
    numbers.insert(id.to_owned(), order.len());
    order.len()
}

fn write_section(
    out: &mut String,
    section: &Section,
    number: &[usize],
    included: &dyn Fn(&str) -> bool,
    numbers: &mut BTreeMap<String, usize>,
    order: &mut Vec<String>,
) {
    let level = (number.len() + 1).min(6);
    let label: Vec<String> = number.iter().map(ToString::to_string).collect();
    let provisional = if matches!(section.state, SectionState::Provisional { .. }) {
        " (provisional)"
    } else {
        ""
    };
    let _ = writeln!(
        out,
        "{} {} {}{provisional}\n",
        "#".repeat(level),
        label.join("."),
        section.title
    );
    if section.state == SectionState::Planned {
        out.push_str("_Not written yet._\n\n");
    } else {
        let source = match section.body_format {
            BodyFormat::Html => super::html::text_with_tokens(&section.body),
            BodyFormat::Markdown | BodyFormat::Unknown(_) => section.body.clone(),
        };
        let body = replace_tokens(&source, included, numbers, order);
        if !body.trim().is_empty() {
            out.push_str(body.trim_end());
            out.push_str("\n\n");
        }
        let unmentioned: Vec<String> = section
            .citations
            .iter()
            .filter(|id| included(id) && !section_body_ids(section).contains(id))
            .map(|id| format!("[{}]", number_of(id, numbers, order)))
            .collect();
        if !unmentioned.is_empty() {
            let _ = writeln!(out, "See {}.\n", unmentioned.join(" "));
        }
        for finding in &section.findings {
            let kind = match finding.kind {
                FindingKind::Risk => "Risk",
                FindingKind::Question => "Question",
                FindingKind::Suggestion => "Suggestion",
                FindingKind::Note => "Note",
            };
            let severity = finding.severity.map_or_default(|severity| {
                format!(
                    " ({})",
                    serde_json::to_value(severity)
                        .ok()
                        .and_then(|value| value.as_str().map(str::to_owned))
                        .unwrap_or_default()
                )
            });
            let cites: Vec<String> = finding
                .citations
                .iter()
                .filter(|id| included(id))
                .map(|id| format!("[{}]", number_of(id, numbers, order)))
                .collect();
            let _ = writeln!(
                out,
                "- **{kind}**{severity}: {}{}{}",
                finding.text.trim(),
                if cites.is_empty() { "" } else { " " },
                cites.join(" ")
            );
        }
        if !section.findings.is_empty() {
            out.push('\n');
        }
    }
}

/// `body` with `[[c7]]` tokens as numbered references; tokens of citations not included are
/// dropped.
fn replace_tokens(
    body: &str,
    included: &dyn Fn(&str) -> bool,
    numbers: &mut BTreeMap<String, usize>,
    order: &mut Vec<String>,
) -> String {
    let mut out = String::with_capacity(body.len());
    let mut rest = body;
    while let Some(start) = rest.find("[[") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("]]") else {
            out.push_str(&rest[start..]);
            return out;
        };
        let id = after[..end].trim();
        if included(id) {
            let _ = write!(out, "[{}]", number_of(id, numbers, order));
        }
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}

fn location(citation: &Citation, version: &GuideVersion, options: &ExportOptions<'_>) -> String {
    let (text, url, suffix) = location_parts(citation, version, options);
    url.map_or_else(
        || format!("`{text}`{suffix}"),
        |url| format!("[{text}]({url}){suffix}"),
    )
}

/// Where a citation is: its `path:lines` text, the address it links to, and what follows the
/// link (` @ <short sha>`, or the live revision's name).
fn location_parts(
    citation: &Citation,
    version: &GuideVersion,
    options: &ExportOptions<'_>,
) -> (String, Option<String>, String) {
    let lines = if citation.lines.start == citation.lines.end {
        citation.lines.start.to_string()
    } else {
        format!("{}-{}", citation.lines.start, citation.lines.end)
    };
    let text = format!("{}:{lines}", citation.path);
    let anchor = if citation.lines.start == citation.lines.end {
        format!("#L{}", citation.lines.start)
    } else {
        format!("#L{}-L{}", citation.lines.start, citation.lines.end)
    };
    match (options.links, citation.revision.commit_oid()) {
        (LinkStyle::Permalink, Some(oid)) => {
            let selector = super::sources::citation_selector(citation, &version.heads);
            let repository = selector
                .and_then(|source| options.repositories.get(source))
                .or_else(|| {
                    // Repository context outside the sources links through the only forge
                    // repository the review has, when it has one. A review with a series
                    // never attributes its context to an unrelated forge repository.
                    if citation.source_id.is_some()
                        || selector.is_some_and(super::sources::is_series_selector)
                        || version
                            .heads
                            .keys()
                            .any(|key| super::sources::is_series_selector(key))
                    {
                        return None;
                    }
                    let mut all = options.repositories.values();
                    match (all.next(), all.next()) {
                        (Some(only), None) => Some(only),
                        _ => None,
                    }
                });
            repository.map_or_else(
                || (text.clone(), None, format!(" @ {}", short(oid))),
                |web| {
                    (
                        text.clone(),
                        Some(format!("{web}/blob/{oid}/{}{anchor}", citation.path)),
                        String::new(),
                    )
                },
            )
        }
        (LinkStyle::Relative, Some(oid)) => (
            text,
            Some(format!("{}{anchor}", citation.path)),
            format!(" @ {}", short(oid)),
        ),
        (_, None) => (text, None, format!(" ({})", live_name(&citation.revision))),
    }
}

/// Text of a page, escaped.
fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Layout of a guide page read in a browser; colors, tables, code, components and diagrams come
/// from the base stylesheet ([`bcode_page::style::browser_stylesheet`]).
const PAGE_STYLE: &str = "body{font-family:system-ui,sans-serif;max-width:60rem;margin:2rem auto;\
padding:0 1rem;line-height:1.5}code,pre,kbd,samp{font-family:ui-monospace,monospace}\
pre{overflow:auto;padding:.5rem}td,th{padding:.2rem .5rem}.bc-cite{text-decoration:none}\
.meta{opacity:.7}.citations li{margin-bottom:1rem}.bc-node,.bc-ba-side,.bc-area,.bc-callout{border-radius:4px}\
.bc-flow{gap:.25rem}.bc-ba,.bc-impact{gap:.5rem}";

/// The stylesheet of a guide page: the base look in both color schemes, then its layout.
fn page_style() -> String {
    format!(
        "{}{PAGE_STYLE}",
        bcode_page::style::browser_stylesheet(
            &bcode_page::style::PagePalette::light(),
            &bcode_page::style::PagePalette::dark(),
        )
    )
}

/// The verification glyph of a citation's badge.
const fn badge_glyph(verification: &Verification) -> (&'static str, &'static str) {
    match verification {
        Verification::Verified { .. } => ("\u{2713}", "verified"),
        Verification::Unverified => ("?", "unverified"),
        Verification::Problem { .. } => ("!", "problem"),
    }
}

/// `version` as one HTML page.
///
/// Every section in outline order (markdown bodies rendered, HTML bodies kept with their
/// components expanded, Mermaid fences as `<pre class="mermaid">` blocks a renderer draws),
/// their findings,
/// and the citations with where they are and their excerpts. Citations link to their entry in the page (`#cite-<id>`); badges are numbered by first use
/// as in markdown. The page is sanitized like any page.
#[must_use]
pub fn render_html(version: &GuideVersion, options: &ExportOptions<'_>) -> String {
    let included = |id: &str| {
        version.citations.get(id).is_some_and(|citation| {
            options.include_unverified || citation.verification.is_verified()
        })
    };
    let numbers = std::cell::RefCell::new((BTreeMap::<String, usize>::new(), Vec::<String>::new()));
    let badge = |id: &str| -> Option<CiteBadge> {
        let citation = version.citations.get(id).filter(|_| included(id))?;
        let mut numbers = numbers.borrow_mut();
        let (map, order) = &mut *numbers;
        let number = number_of(id, map, order);
        let (glyph, class) = badge_glyph(&citation.verification);
        Some(CiteBadge {
            text: format!("[{number}]{glyph}"),
            class,
        })
    };
    let mut out = String::new();
    let title = format!("{} · v{}", options.title, version.version);
    let _ = write!(
        out,
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>{}</title><style>{}</style></head><body><h1>{}</h1>",
        escape(&title),
        page_style(),
        escape(&title)
    );
    for (number, section) in chosen(&version.outline, &options.sections) {
        page_section(&mut out, &number, section, &badge, &options.repositories);
    }
    let order = numbers.borrow().1.clone();
    page_citations(&mut out, &order, version, options);
    out.push_str("</body></html>");
    bcode_page::html::sanitize(&out).0
}

/// One section of a guide page: its numbered heading, body and findings.
fn page_section(
    out: &mut String,
    number: &[usize],
    section: &Section,
    badge: &dyn Fn(&str) -> Option<CiteBadge>,
    repositories: &BTreeMap<String, String>,
) {
    let level = (number.len() + 1).min(6);
    let label: Vec<String> = number.iter().map(ToString::to_string).collect();
    let _ = write!(
        out,
        "<section id=\"section-{}\"><h{level}>{} {}</h{level}>",
        escape(&section.id),
        label.join("."),
        escape(&section.title)
    );
    if section.state == SectionState::Planned {
        out.push_str("<p class=\"meta\">Not written yet.</p>");
    }
    match &section.body_format {
        BodyFormat::Html => {
            out.push_str(&super::pages::browser_links(
                &super::html::render(&section.body, &badge, CiteLinks::Anchor),
                repositories,
            ));
        }
        BodyFormat::Markdown => {
            use bcode_page::diagrams::{MarkdownRun, block_html, markdown_fences};
            for run in markdown_fences(&section.body) {
                match run {
                    MarkdownRun::Markdown(text) => {
                        let markdown = markdown_with_links(&text, &badge);
                        pulldown_cmark::html::push_html(
                            out,
                            pulldown_cmark::Parser::new_ext(
                                &markdown,
                                pulldown_cmark::Options::all(),
                            ),
                        );
                    }
                    MarkdownRun::Mermaid(source) => out.push_str(&block_html(&source)),
                }
            }
        }
        BodyFormat::Unknown(_) => {
            let _ = write!(out, "<pre>{}</pre>", escape(&section.body));
        }
    }
    if !section.findings.is_empty() {
        out.push_str("<ul class=\"findings\">");
        for finding in &section.findings {
            let kind = match finding.kind {
                FindingKind::Risk => "Risk",
                FindingKind::Question => "Question",
                FindingKind::Suggestion => "Suggestion",
                FindingKind::Note => "Note",
            };
            let _ = write!(out, "<li><b>{kind}</b>: {}", escape(finding.text.trim()));
            for id in &finding.citations {
                if let Some(badge) = badge(id) {
                    let _ = write!(
                        out,
                        " <a class=\"bc-cite bc-{}\" href=\"#cite-{}\">{}</a>",
                        badge.class,
                        escape(id),
                        escape(&badge.text)
                    );
                }
            }
            out.push_str("</li>");
        }
        out.push_str("</ul>");
    }
    for id in &section.citations {
        let _ = badge(id);
    }
    out.push_str("</section>");
}

/// The citations of a guide page in badge order: where each is, how it relates and checked
/// out, and its excerpt.
fn page_citations(
    out: &mut String,
    order: &[String],
    version: &GuideVersion,
    options: &ExportOptions<'_>,
) {
    if !order.is_empty() {
        out.push_str("<h2>Citations</h2><ol class=\"citations\">");
        for id in order {
            let Some(citation) = version.citations.get(id) else {
                continue;
            };
            let (text, url, suffix) = location_parts(citation, version, options);
            let place = url.map_or_else(
                || format!("<code>{}</code>", escape(&text)),
                |url| {
                    format!(
                        "<a href=\"{}\"><code>{}</code></a>",
                        escape(&url),
                        escape(&text)
                    )
                },
            );
            let _ = write!(
                out,
                "<li id=\"cite-{}\">{place}{} · {} · {} · {}",
                escape(id),
                escape(&suffix),
                side_name(citation.side),
                relation_name(citation.relation),
                verification_name(&citation.verification)
            );
            if !citation.excerpt.is_empty() {
                let _ = write!(out, "<pre>{}</pre>", escape(&citation.excerpt));
            }
            out.push_str("</li>");
        }
        out.push_str("</ol>");
    }
}

/// Markdown with `[[c7]]` tokens as links to the citations' entries in the page.
fn markdown_with_links(body: &str, badge: &dyn Fn(&str) -> Option<CiteBadge>) -> String {
    let mut out = String::with_capacity(body.len());
    let mut rest = body;
    while let Some(start) = rest.find("[[") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("]]") else {
            out.push_str(&rest[start..]);
            return out;
        };
        let id = after[..end].trim();
        if let Some(badge) = badge(id) {
            let text = badge.text.replace('[', "\\[").replace(']', "\\]");
            let _ = write!(out, "[{text}](#cite-{id})");
        }
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}

fn short(oid: &str) -> String {
    oid.chars().take(7).collect()
}

const fn live_name(revision: &RevisionRef) -> &'static str {
    match revision {
        RevisionRef::WorkingTree => "working tree",
        RevisionRef::Index => "index",
        RevisionRef::EmptyTree => "empty tree",
        RevisionRef::Commit { .. } => "commit",
    }
}

const fn side_name(side: ReviewLineSide) -> &'static str {
    match side {
        ReviewLineSide::New => "new",
        ReviewLineSide::Old => "old",
    }
}

const fn relation_name(relation: CitationRelation) -> &'static str {
    match relation {
        CitationRelation::Changed => "changed",
        CitationRelation::HunkContext => "hunk context",
        CitationRelation::Unchanged => "unchanged",
        CitationRelation::InReview => "in review",
        CitationRelation::OutsideReview => "outside the review",
    }
}

const fn verification_name(verification: &Verification) -> &'static str {
    match verification {
        Verification::Verified { .. } => "verified",
        Verification::Unverified => "unverified",
        Verification::Problem { .. } => "unverified (problem)",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_code_review_models::{
        Finding, GuideHead, GuideOrigin, GuideStatus, REVIEW_GUIDE_SCHEMA_VERSION,
        ReviewLineInterval, ReviewThreadSeverity, SectionKind,
    };

    const OID: &str = "0123456789abcdef0123456789abcdef01234567";

    fn citation(id: &str, source: Option<&str>, verified: bool) -> Citation {
        Citation {
            id: id.to_owned(),
            source_id: source.map(str::to_owned),
            path: "net/budget.rs".to_owned(),
            side: ReviewLineSide::New,
            lines: ReviewLineInterval { start: 12, end: 40 },
            revision: RevisionRef::commit(OID),
            blob_oid: None,
            quote_hash: String::new(),
            excerpt: String::new(),
            relation: CitationRelation::Changed,
            verification: if verified {
                Verification::Verified {
                    at_ms: 1,
                    adjusted_from: None,
                }
            } else {
                Verification::Unverified
            },
        }
    }

    fn version() -> GuideVersion {
        GuideVersion {
            guide_id: "g".to_owned(),
            version: 2,
            schema_version: REVIEW_GUIDE_SCHEMA_VERSION,
            heads: BTreeMap::from([(
                "pr".to_owned(),
                GuideHead {
                    base: RevisionRef::commit(OID),
                    head: RevisionRef::commit(OID),
                    label: "#7".to_owned(),
                },
            )]),
            based_on: None,
            origin: GuideOrigin::default(),
            status: GuideStatus::Complete,
            generation: None,
            outline: vec![Section {
                id: "s1".to_owned(),
                kind: SectionKind::Step,
                title: "Budget".to_owned(),
                body: "A token bucket [[c1]], refilled [[c2]].".to_owned(),
                findings: vec![Finding {
                    id: "f1".to_owned(),
                    kind: FindingKind::Risk,
                    severity: Some(ReviewThreadSeverity::Warning),
                    text: "Refill races.".to_owned(),
                    citations: vec!["c1".to_owned()],
                    drafted_thread_id: None,
                }],
                citations: vec!["c1".to_owned(), "c2".to_owned()],
                children: Vec::new(),
                state: SectionState::Written,
                refreshed_from: None,
                body_format: bcode_code_review_models::BodyFormat::Markdown,
                parts: Vec::new(),
                checks: Vec::new(),
            }],
            citations: BTreeMap::from([
                ("c1".to_owned(), citation("c1", Some("pr"), true)),
                ("c2".to_owned(), citation("c2", None, false)),
            ]),
            retired_sections: Vec::new(),
            created_at_ms: 0,
            updated_at_ms: 0,
        }
    }

    #[test]
    fn citations_render_as_permalinks_numbered_by_first_use() {
        let options = ExportOptions {
            title: "Retry budget",
            repositories: BTreeMap::from([("pr".to_owned(), "https://github.com/o/r".to_owned())]),
            include_unverified: true,
            ..ExportOptions::default()
        };
        let markdown = render_markdown(&version(), &options);
        assert!(markdown.starts_with("# Retry budget · v2"), "{markdown}");
        assert!(
            markdown.contains("A token bucket [1], refilled [2]."),
            "{markdown}"
        );
        assert!(
            markdown.contains("- **Risk** (warning): Refill races. [1]"),
            "{markdown}"
        );
        assert!(
            markdown.contains(&format!(
                "1. [net/budget.rs:12-40](https://github.com/o/r/blob/{OID}/net/budget.rs#L12-L40) · new · changed · verified"
            )),
            "{markdown}"
        );
        assert!(
            markdown.contains("2. [net/budget.rs:12-40](https://github.com/o/r/blob/"),
            "repository context links through the only repository: {markdown}"
        );
        assert!(markdown.contains("unverified"), "{markdown}");
    }

    #[test]
    fn unverified_citations_can_be_left_out_and_others_render_with_short_shas() {
        let options = ExportOptions {
            title: "Retry budget",
            include_unverified: false,
            ..ExportOptions::default()
        };
        let markdown = render_markdown(&version(), &options);
        assert!(
            markdown.contains("A token bucket [1], refilled ."),
            "{markdown}"
        );
        assert!(
            markdown.contains("1. `net/budget.rs:12-40` @ 0123456"),
            "{markdown}"
        );
        assert!(!markdown.contains("2. "), "{markdown}");
    }

    #[test]
    fn commit_group_context_never_borrows_an_unrelated_pr_repository() {
        let mut version = version();
        let key = bcode_code_review_models::ReviewGroupKey::Combined {
            source_id: "commits".to_owned(),
        }
        .selector();
        version.heads.insert(
            key.clone(),
            GuideHead {
                base: RevisionRef::commit(OID),
                head: RevisionRef::commit(OID),
                label: "Selected commits".to_owned(),
            },
        );
        let options = ExportOptions {
            repositories: BTreeMap::from([("pr".to_owned(), "https://github.com/o/r".to_owned())]),
            ..ExportOptions::default()
        };
        for source in [Some(key.as_str()), None] {
            let cited = citation("c", source, true);
            assert_eq!(
                location(&cited, &version, &options),
                "`net/budget.rs:12-40` @ 0123456"
            );
        }
    }

    #[test]
    fn github_pull_request_sources_link_to_their_repository() {
        let source = |id: &str, kind: ReviewSourceKind| ReviewSource {
            id: id.to_owned(),
            kind,
            label: id.to_owned(),
            included: true,
        };
        let repositories = forge_repositories(&[
            source(
                "pr",
                ReviewSourceKind::PullRequest {
                    provider: "github".to_owned(),
                    repository: "o/r".to_owned(),
                    number: 7,
                },
            ),
            source(
                "layer",
                ReviewSourceKind::StackLayer {
                    provider: "github".to_owned(),
                    repository: "o/s".to_owned(),
                    number: 8,
                },
            ),
            source(
                "elsewhere",
                ReviewSourceKind::PullRequest {
                    provider: "gitlab".to_owned(),
                    repository: "o/r".to_owned(),
                    number: 9,
                },
            ),
            source("commit", ReviewSourceKind::LastCommit),
        ]);
        assert_eq!(
            repositories,
            BTreeMap::from([
                ("layer".to_owned(), "https://github.com/o/s".to_owned()),
                ("pr".to_owned(), "https://github.com/o/r".to_owned()),
            ])
        );
    }

    /// The version with its step written as an HTML body.
    fn html_version() -> GuideVersion {
        let mut version = version();
        let step = &mut version.outline[0];
        step.body_format = BodyFormat::Html;
        step.body = "<bc-section id=\"flow\" title=\"Flow\"><p>A <bc-cite ref=\"c1\">token \
                     bucket</bc-cite>, refilled <bc-cite ref=\"c2\"></bc-cite> in \
                     <bc-file path=\"net/budget.rs\" line=\"50\">refill</bc-file>.</p>\
                     </bc-section>"
            .to_owned();
        version.citations.get_mut("c1").expect("c1").excerpt = "struct <Budget>".to_owned();
        version
    }

    #[test]
    fn html_sections_export_to_markdown_as_their_text_with_numbered_citations() {
        let options = ExportOptions {
            title: "Retry budget",
            include_unverified: true,
            ..ExportOptions::default()
        };
        let markdown = render_markdown(&html_version(), &options);
        assert!(
            markdown.contains("A token bucket [1], refilled [2] in refill (net/budget.rs:50)."),
            "{markdown}"
        );
        assert!(
            !markdown.contains("See ["),
            "every citation is mentioned: {markdown}"
        );
        assert!(
            markdown.contains("1. `net/budget.rs:12-40` @ 0123456"),
            "{markdown}"
        );
    }

    #[test]
    fn a_guide_renders_as_one_page_whose_citations_link_to_their_excerpts() {
        let options = ExportOptions {
            title: "Retry <budget>",
            include_unverified: true,
            ..ExportOptions::default()
        };
        let mut version = html_version();
        let mut markdown = version.outline[0].clone();
        markdown.id = "s2".to_owned();
        markdown.body_format = BodyFormat::Markdown;
        markdown.body = "Markdown cites [[c2]] and **bold**.".to_owned();
        markdown.findings.clear();
        version.outline.push(markdown);
        let page = render_html(&version, &options);
        assert!(
            page.contains("<title>Retry &lt;budget&gt; · v2</title>"),
            "{page}"
        );
        assert!(
            page.contains("<section class=\"bc-section\" id=\"flow\">"),
            "HTML bodies keep their parts: {page}"
        );
        assert!(
            page.contains(
                "<a class=\"bc-cite bc-verified\" href=\"#cite-c1\">token bucket [1]\u{2713}</a>"
            ),
            "{page}"
        );
        assert!(
            page.contains("<a class=\"bc-cite bc-unverified\" href=\"#cite-c2\">[2]?</a>"),
            "{page}"
        );
        assert!(
            page.contains("<a href=\"#cite-c2\">[2]?</a>"),
            "markdown citations link the same way: {page}"
        );
        assert!(
            page.contains("<strong>bold</strong>"),
            "markdown is rendered: {page}"
        );
        assert!(
            page.contains("<li id=\"cite-c1\"><code>net/budget.rs:12-40</code> @ 0123456"),
            "{page}"
        );
        assert!(
            page.contains("<pre>struct &lt;Budget&gt;</pre>"),
            "citations show their excerpt: {page}"
        );
        assert!(
            page.contains("<a class=\"bc-file\" title=\"net/budget.rs:50\">refill</a>"),
            "{page}"
        );
    }

    /// A section titled `id`, with `children`.
    fn titled(id: &str, children: Vec<Section>) -> Section {
        let mut section = version().outline.remove(0);
        section.id = id.to_owned();
        section.title = format!("Title {id}");
        section.body = format!("Body {id}");
        section.findings.clear();
        section.citations.clear();
        section.children = children;
        section
    }

    #[test]
    fn a_chosen_section_exports_with_everything_below_it_once() {
        let mut version = version();
        version.outline = vec![
            titled(
                "a",
                vec![
                    titled("a1", vec![titled("a1x", Vec::new())]),
                    titled("a2", Vec::new()),
                ],
            ),
            titled("b", vec![titled("b1", Vec::new())]),
        ];
        let exported = |sections: &[&str]| -> Vec<Vec<&'static str>> {
            let options = ExportOptions {
                title: "Guide",
                sections: sections.iter().map(|id| (*id).to_owned()).collect(),
                ..ExportOptions::default()
            };
            [
                render_markdown(&version, &options),
                render_html(&version, &options),
            ]
            .iter()
            .map(|text| {
                ["a", "a1", "a1x", "a2", "b", "b1"]
                    .into_iter()
                    .flat_map(|id| {
                        let body = format!("Body {id}");
                        let whole = text
                            .match_indices(&body)
                            .filter(|(at, _)| {
                                !text[at + body.len()..]
                                    .starts_with(|next: char| next.is_alphanumeric())
                            })
                            .count();
                        std::iter::repeat_n(id, whole)
                    })
                    .collect()
            })
            .collect()
        };
        for (chosen, contents) in [
            (&["a"][..], &["a", "a1", "a1x", "a2"][..]),
            (&["a1"], &["a1", "a1x"]),
            (&["a", "a1", "b1"], &["a", "a1", "a1x", "a2", "b1"]),
            (&[], &["a", "a1", "a1x", "a2", "b", "b1"]),
        ] {
            assert_eq!(exported(chosen), [contents, contents], "{chosen:?}");
        }
    }
}
