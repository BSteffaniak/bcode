//! Building attached pages into guide sections against a two-layer stack.

use super::super::freshness::{FreshnessInput, citation_freshness, stale_sections};
use super::super::links::fixture::{B, C, stack};
use super::*;
use bcode_code_review_models::{Freshness, SectionKind, Verification};

const OVERVIEW: &str = r##"<!DOCTYPE html><html><head><title>Retry overview</title>
<style>h1 { margin: 0 }</style></head><body>
<h1>Retry overview</h1>
<p>The loop lives in <a href="src/retry.rs#L3-L4" title="the loop">the retry loop</a>
(<a href="src/retry.rs#L2-L9">the loop <code>retry c 6 retry c 7</code> and on</a>,
<a href="src/retry.rs#L2-L9">the <code>retry</code> mention</a>),
checked: <a href="src/retry.rs#L25-L26"><code>retry c 25
retry c 26</code></a>,
mismatched: <a href="src/retry.rs#L5"><code>nothing like this line</code></a>.</p>
<h2 id="old-side">Before the change</h2>
<p><a href="src/retry.rs@base#L2">old loop</a> and <a href="src/retry.rs#L2-L3?side=old">old too</a>,
pinned <a href="src/retry.rs@bbbbbbb#L7">at #101's head</a>,
<a href="https://github.com/acme/widgets/blob/ccccccc333/src/parse/lib.rs#L1-L2">permalink</a>.</p>
<h2>Layers &amp; pages</h2>
<p>See <a href="#101">the first layer</a>, <a href="pr:102">the second</a>,
<a href="page:layers#l102">its page</a>, <a href="#old-side">above</a>,
<a href="src/parse/lib.rs">the parser file</a>, <a href="https://example.com/doc">docs</a>.</p>
<h3>Broken</h3>
<p><a href="page:missing">a missing page</a>, <a href="src/retry.rs@deadbeef#L1">bad pin</a>,
<a href="src/retry.rs#L99">past the end</a>, <a href="docs/nowhere.md">plain</a>.</p>
</body></html>"##;

const LAYERS: &str = r#"<h1 id="top">Layers</h1>
<h2 id="l102">#102 adds the parser</h2>
<p><a href="lib.rs#L3-L5"><code>lib c 3 lib c 4 lib c 5</code></a> and back to <a href="page:overview#old-side">the overview</a>.</p>
<bc-callout kind="note" title="Compat">Still <bc-cite file="README.md" lines="1" quote="readme x 1">cited</bc-cite>.</bc-callout>"#;

fn context() -> LinkContext {
    LinkContext {
        repositories: ["acme/widgets".to_owned()].into(),
        source_repositories: BTreeMap::new(),
        pages: BTreeSet::new(),
    }
}

fn pages() -> Vec<PageInput> {
    vec![
        PageInput {
            page_id: "overview".to_owned(),
            section_id: "s1".to_owned(),
            title: None,
            html: OVERVIEW.to_owned(),
        },
        PageInput {
            page_id: "layers".to_owned(),
            section_id: "s2".to_owned(),
            title: Some("Layer by layer".to_owned()),
            html: LAYERS.to_owned(),
        },
    ]
}

fn built() -> PagesDocument {
    build(&stack(), &context(), &pages(), 1_000)
}

/// `href="…"` as stored (attribute-escaped).
fn href_attr(href: &str) -> String {
    format!("href=\"{}\"", href.replace('&', "&amp;"))
}

/// The citation a page section cites at `position` (first use first).
fn cited(document: &PagesDocument, section: usize, position: usize) -> Citation {
    let id = &document.outline[section].citations[position];
    document.citations[id].clone()
}

#[test]
fn every_page_becomes_a_titled_html_section_with_heading_parts() {
    let document = built();
    let titles: Vec<(&str, &str)> = document
        .outline
        .iter()
        .map(|section| (section.id.as_str(), section.title.as_str()))
        .collect();
    assert_eq!(titles, [("s1", "Retry overview"), ("s2", "Layer by layer")]);
    for section in &document.outline {
        assert!(section.body_format.is_html());
        assert_eq!(
            section.kind,
            SectionKind::Topic {
                key: GUIDE_PAGE_SECTION_KEY.to_owned()
            }
        );
    }
    let parts: Vec<(&str, &str)> = document.outline[0]
        .parts
        .iter()
        .map(|part| (part.id.as_str(), part.title.as_str()))
        .collect();
    assert_eq!(
        parts,
        [
            ("retry-overview", "Retry overview"),
            ("old-side", "Before the change"),
            ("layers-pages", "Layers & pages"),
            ("broken", "Broken"),
        ]
    );
    // Headings carry the ids the outline scrolls to; existing ids are kept.
    let body = &document.outline[0].body;
    assert!(body.contains("<h1 id=\"retry-overview\">"), "{body}");
    assert!(body.contains("<h2 id=\"old-side\">"), "{body}");
    // Each part cites what lies under its heading.
    assert_eq!(document.outline[0].parts[0].citations.len(), 5);
    assert_eq!(document.outline[0].parts[1].citations.len(), 4);
}

#[test]
fn file_links_become_checked_citations_of_the_right_source_and_side() {
    let document = built();
    let first = cited(&document, 0, 0);
    assert_eq!(
        (
            first.source_id.as_deref(),
            first.path.as_str(),
            first.lines.start,
            first.lines.end
        ),
        (Some("l102"), "src/retry.rs", 3, 4)
    );
    assert_eq!(first.revision.commit_oid(), Some(C));
    assert_eq!(first.excerpt, "retry c 3\nretry c 4");
    assert_eq!(first.verification, Verification::Unverified);
    // A link wrapping code is checked: matching text verifies it, other text is a problem.
    // Only the code inside a link is its excerpt.
    assert!(cited(&document, 0, 1).verification.is_verified());
    // A short code mention is not an excerpt: the link is checked as a range.
    assert_eq!(
        cited(&document, 0, 2).verification,
        Verification::Unverified
    );
    assert!(cited(&document, 0, 3).verification.is_verified());
    assert!(matches!(
        cited(&document, 0, 4).verification,
        Verification::Problem { .. }
    ));
    let old = cited(&document, 0, 5);
    assert_eq!(
        (old.side, old.source_id.as_deref()),
        (ReviewLineSide::Old, Some("l101"))
    );
    assert_eq!(old.excerpt, "retry a 2");
    let pinned = cited(&document, 0, 7);
    assert_eq!(pinned.revision.commit_oid(), Some(B));
    let permalink = cited(&document, 0, 8);
    assert_eq!(
        (permalink.path.as_str(), permalink.source_id.as_deref()),
        ("src/parse/lib.rs", Some("l102"))
    );
    // The second page: a completed path with an excerpt, and a compatibility element.
    let completed = cited(&document, 1, 0);
    assert_eq!(completed.path, "src/parse/lib.rs");
    assert!(completed.verification.is_verified());
    assert_eq!(cited(&document, 1, 1).path, "README.md");
    assert!(cited(&document, 1, 1).verification.is_verified());
}

#[test]
fn navigation_links_and_broken_links_are_rewritten_visibly() {
    let document = built();
    let body = &document.outline[0].body;
    assert!(
        body.contains(&href_attr(&layer_href(101, "l101"))),
        "{body}"
    );
    assert!(
        body.contains(&href_attr(&layer_href(102, "l102"))),
        "{body}"
    );
    assert!(
        body.contains(&href_attr(&section_href("s2", Some("l102")))),
        "{body}"
    );
    assert!(
        body.contains(&href_attr(&section_href("s1", Some("old-side")))),
        "{body}"
    );
    assert!(body.contains("data-href=\"#101\""), "{body}");
    assert!(
        body.contains("<bc-file path=\"src/parse/lib.rs\""),
        "{body}"
    );
    assert!(body.contains("href=\"https://example.com/doc\""), "{body}");
    assert!(
        body.contains("href=\"docs/nowhere.md\">plain</a>"),
        "{body}"
    );
    // Links that name nothing are marked, never dropped.
    let codes: Vec<&str> = document
        .broken
        .iter()
        .map(|link| link.code.as_str())
        .collect();
    assert_eq!(
        codes,
        [links::LINK_UNKNOWN_PAGE, links::LINK_UNKNOWN_REVISION]
    );
    assert!(body.contains("a missing page ⚠</a>"), "{body}");
    assert!(body.contains("class=\"bc-broken\""), "{body}");
    let past_end = document
        .citations
        .values()
        .find(|citation| citation.lines.start == 99)
        .expect("kept");
    assert!(matches!(
        past_end.verification,
        Verification::Problem { .. }
    ));
    let links = other_links(body);
    assert_eq!(
        links,
        OtherLinks {
            resolved: 5,
            broken: 2
        }
    );
    // The second page links back to the first by section.
    assert!(
        document.outline[1]
            .body
            .contains(&href_attr(&section_href("s1", Some("old-side"))))
    );
}

#[test]
fn hrefs_of_layers_and_sections_round_trip() {
    assert_eq!(
        layer_of_href(&layer_href(7, "pr/7")),
        Some((7, Some("pr/7".to_owned())))
    );
    assert_eq!(
        section_of_href(&section_href("s3", Some("a b"))),
        Some(("s3".to_owned(), Some("a b".to_owned())))
    );
    assert_eq!(
        section_of_href(&section_href("s3", None)),
        Some(("s3".to_owned(), None))
    );
    assert_eq!(layer_of_href("bcode://guide?pr=7"), None);
}

#[test]
fn bc_sections_keep_their_parts_and_oversized_pages_show_a_notice() {
    let page = PageInput {
        page_id: "compat".to_owned(),
        section_id: "s1".to_owned(),
        title: None,
        html: "<h1>Ignored</h1><bc-section id=\"one\" title=\"One\">x</bc-section>".to_owned(),
    };
    let document = build(&stack(), &context(), &[page], 1);
    let parts: Vec<&str> = document.outline[0]
        .parts
        .iter()
        .map(|part| part.id.as_str())
        .collect();
    assert_eq!(parts, ["one"]);
    let huge = PageInput {
        page_id: "huge".to_owned(),
        section_id: "s1".to_owned(),
        title: Some("Huge".to_owned()),
        html: format!(
            "<h1>Huge</h1><p>{}</p>",
            "x".repeat(MAX_GUIDE_PAGE_BODY_BYTES)
        ),
    };
    let document = build(&stack(), &context(), &[huge], 1);
    assert!(
        document.outline[0]
            .body
            .contains("larger than a guide section holds")
    );
    assert_eq!(document.outline[0].parts, []);
}

#[test]
fn a_change_to_cited_lines_makes_the_link_and_its_heading_stale() {
    let document = built();
    let first = cited(&document, 0, 0);
    // The cited lines changed in a later push: the text is no longer where it was.
    let mut review = stack();
    let mut lines = review.contents[&(C.to_owned(), "src/retry.rs".to_owned())].clone();
    lines[2] = "retry rewritten".to_owned();
    review.set(C, "src/retry.rs", lines.clone());
    let changed = [(3, 3)];
    let freshness = citation_freshness(
        &first,
        FreshnessInput {
            same_content: false,
            lines: Some(&lines),
            changed: Some(&changed),
        },
    );
    assert!(freshness.is_stale(), "{freshness:?}");
    let marks: BTreeMap<String, Freshness> = [(first.id.clone(), freshness)].into();
    let stale = stale_sections(&document.outline, &marks);
    assert!(stale.contains(&"s1".to_owned()), "{stale:?}");
    assert!(stale.contains(&"s1#retry-overview".to_owned()), "{stale:?}");
    assert!(!stale.contains(&"s1#old-side".to_owned()), "{stale:?}");
    // Lines that only moved follow their text.
    let mut moved = vec!["new first line".to_owned()];
    moved.extend(
        stack().contents[&(C.to_owned(), "src/retry.rs".to_owned())]
            .iter()
            .cloned(),
    );
    let freshness = citation_freshness(
        &first,
        FreshnessInput {
            same_content: false,
            lines: Some(&moved),
            changed: None,
        },
    );
    assert!(
        matches!(&freshness, Freshness::Moved { lines } if lines.start == 4),
        "{freshness:?}"
    );
}

#[test]
fn browser_views_link_layers_to_pull_requests_and_pages_to_anchors() {
    let document = built();
    let repositories: BTreeMap<String, String> = [(
        "l101".to_owned(),
        "https://github.com/acme/widgets".to_owned(),
    )]
    .into();
    let html = browser_links(&document.outline[0].body, &repositories);
    assert!(
        html.contains("href=\"https://github.com/acme/widgets/pull/101\""),
        "{html}"
    );
    assert!(
        html.contains("href=\"https://github.com/acme/widgets/pull/102\""),
        "{html}"
    );
    assert!(html.contains("href=\"#l102\""), "{html}");
    assert!(html.contains("href=\"#old-side\""), "{html}");
    assert!(!html.contains("bcode://layer"), "{html}");
    assert!(!html.contains("bcode://guide-page"), "{html}");
    let unknown = browser_links(&document.outline[0].body, &BTreeMap::new());
    assert!(unknown.contains("href=\"#pr-101\""), "{unknown}");
}

#[test]
fn pages_stating_a_place_come_first_in_that_order_and_the_rest_keep_theirs() {
    let page = |id: &str, head: &str| PageInput {
        page_id: id.to_owned(),
        section_id: id.to_owned(),
        title: None,
        html: format!("<html><head>{head}</head><body><h1>{id}</h1></body></html>"),
    };
    let mut pages = vec![
        page("layer-2", "<meta name=\"guide-order\" content=\"2\">"),
        page("notes", ""),
        page("layer-1", "<meta name=\"guide-order\" content=\"1\">"),
        page("overview", "<meta name=\"Guide-Order\" content=\" 0 \">"),
        page("appendix", "<meta name=\"guide-order\" content=\"soon\">"),
    ];
    order_pages(&mut pages);
    let ids: Vec<&str> = pages.iter().map(|page| page.page_id.as_str()).collect();
    assert_eq!(ids, ["overview", "layer-1", "layer-2", "notes", "appendix"]);
}
