//! Agent-authored pages as the review's guide: attached pages are the guide shown, their
//! headings its outline, their plain links badged citations whose clicks drive the diff, cited
//! lines lead back to the heading linking them, page links select the other page, and the pane
//! states how the links resolved.

use super::guide::{cited, cursor_line, selected, setup_configured};
use super::interaction::{Setup, fixture, move_to};
use super::stable;
use bcode_code_review::assistant::guide_pages::{AttachOutcome, AttachPage};
use bcode_code_review::assistant::{ReviewRef, ReviewTools};
use bcode_code_review::document::ItemKey;
use bcode_code_review::guide::config::GuideConfig;
use bcode_code_review_models::ReviewLineSide;
use bcode_page_models::{PageId, PagePolicy, PageRef, PageVersion};

const SESSION: &str = "session-pages";

fn page(id: &str, html: String) -> PageRef {
    PageRef {
        page_id: PageId::new(id).expect("id"),
        version: Some(PageVersion(1)),
        title: None,
        policy: PagePolicy::default(),
        fallback_text: String::new(),
        html: Some(html),
        html_digest: id.to_owned(),
        libraries: Vec::new(),
        library_artifact: None,
    }
}

/// A review whose guide is two attached pages: `overview` links the first changed line under
/// its "The change" heading, a missing page, and `details`, whose "Risks" heading links back.
fn paged() -> (Setup, crate::testing::fixture::GitFixture) {
    let fixture = fixture();
    let mut setup = setup_configured(&fixture, 170, 44, GuideConfig::default());
    let (file, line) = cited(&setup.scenario).changed;
    let overview = format!(
        "<h1>Overview</h1><p>Read this first.</p><h2 id=\"change\">The change</h2>\
         <p>See <a href=\"{}#L{line}\">the changed line</a>.</p><h2>Loose ends</h2>\
         <p><a href=\"page:missing\">a missing page</a> and <a href=\"page:details#risks\">the \
         risks</a>.</p>",
        file.path
    );
    let details = "<h1>Details</h1><h2 id=\"risks\">Risks</h2><p>Back to \
                   <a href=\"page:overview#change\">the change</a>.</p>"
        .to_owned();
    let services = setup.backend.services();
    let data = services.data();
    let mut tools = ReviewTools::new(&data, services.store());
    let review = tools
        .open(
            std::path::Path::new(&setup.workspace.repo_root),
            &ReviewRef::Workspace(setup.workspace.id.clone()),
        )
        .expect("open");
    for (id, html) in [("overview", overview), ("details", details)] {
        let outcome = tools
            .attach_page(
                &review,
                &AttachPage {
                    session_id: SESSION.to_owned(),
                    conversation: None,
                    turn: None,
                    page: page(id, html),
                    model: None,
                    effort: None,
                },
            )
            .expect("attach");
        assert!(
            matches!(outcome, AttachOutcome::Attached { .. }),
            "{outcome:?}"
        );
    }
    setup.scenario.surface_mut().reload_guide();
    stable(&mut setup.scenario);
    (setup, fixture)
}

#[test]
fn attached_pages_are_the_guide_with_their_headings_as_the_outline_and_a_trust_summary() {
    let (mut setup, _fixture) = paged();
    let guide = setup
        .scenario
        .surface()
        .guide()
        .expect("the pages guide is shown");
    assert!(guide.is_pages());
    let entries: Vec<&str> = guide
        .entries
        .iter()
        .map(|entry| entry.id.as_str())
        .collect();
    assert_eq!(
        entries,
        ["s1", "s1#change", "s1#loose-ends", "s2", "s2#risks"]
    );
    let trust = guide.link_trust();
    assert_eq!(
        (trust.links, trust.ok, trust.broken),
        (4, 3, 1),
        "{trust:?}"
    );
    setup.scenario.key("alt+g");
    let screen = stable(&mut setup.scenario);
    let text = screen.text();
    assert!(
        text.contains("links 4 · 3 ok · ◈0 · 0 changed · 1 broken"),
        "{text}"
    );
    // The one file link covers its hunk of the review's changed hunks.
    let (covered, hunks) = setup
        .scenario
        .surface()
        .guide()
        .and_then(|guide| guide.coverage)
        .expect("coverage is told");
    assert_eq!(covered, 1);
    assert!(hunks > 1, "{hunks}");
    assert!(text.contains("The change"), "{text}");
}

#[test]
fn clicking_a_plain_link_in_a_page_goes_to_its_lines() {
    let (mut setup, _fixture) = paged();
    let changed = cited(&setup.scenario).changed;
    setup.scenario.key("alt+g");
    let screen = stable(&mut setup.scenario);
    let text = screen.text();
    let at = screen
        .find("the changed line [1]")
        .unwrap_or_else(|| panic!("the page is laid out in the panel:\n{text}"));
    assert_ne!(cursor_line(&setup.scenario), Some(changed.clone()));
    setup.scenario.click(at.x, at.y);
    stable(&mut setup.scenario);
    assert_eq!(cursor_line(&setup.scenario), Some(changed));
}

#[test]
fn a_cited_line_leads_back_to_the_heading_that_links_it() {
    let (mut setup, _fixture) = paged();
    let (file, line) = cited(&setup.scenario).changed;
    let index = setup
        .scenario
        .surface()
        .document()
        .unwrap()
        .index_of(&ItemKey::Line {
            file,
            side: ReviewLineSide::New,
            line,
        })
        .expect("the changed line is shown");
    move_to(&mut setup.scenario, index);
    setup.scenario.key("'");
    stable(&mut setup.scenario);
    assert_eq!(selected(&setup.scenario), "s1#change");
}

#[test]
fn a_page_link_selects_the_other_pages_heading() {
    let (mut setup, _fixture) = paged();
    setup.scenario.key("alt+g");
    let screen = stable(&mut setup.scenario);
    let text = screen.text();
    let at = screen
        .find("the risks")
        .unwrap_or_else(|| panic!("the link is painted:\n{text}"));
    setup.scenario.click(at.x, at.y);
    stable(&mut setup.scenario);
    stable(&mut setup.scenario);
    assert_eq!(selected(&setup.scenario), "s2#risks");
}

#[test]
fn stepping_moves_between_pages_and_headings_are_entries_within_them() {
    let (mut setup, _fixture) = paged();
    setup.scenario.key("alt+g");
    stable(&mut setup.scenario);
    assert_eq!(selected(&setup.scenario), "s1");
    setup.scenario.key("alt+down");
    let screen = stable(&mut setup.scenario);
    assert_eq!(selected(&setup.scenario), "s2", "{}", screen.text());
    assert!(screen.text().contains("2 of 2"), "{}", screen.text());
    setup.scenario.key("alt+down");
    stable(&mut setup.scenario);
    assert_eq!(selected(&setup.scenario), "s2", "the last page stays");
    setup.scenario.key("alt+up");
    stable(&mut setup.scenario);
    assert_eq!(selected(&setup.scenario), "s1");
    // Forward from a heading goes to the next page; back from one shows its page's top.
    let screen = stable(&mut setup.scenario);
    let at = screen
        .find("Loose ends")
        .unwrap_or_else(|| panic!("the outline lists the heading:\n{}", screen.text()));
    setup.scenario.click(at.x, at.y);
    stable(&mut setup.scenario);
    assert_eq!(selected(&setup.scenario), "s1#loose-ends");
    setup.scenario.key("alt+up");
    stable(&mut setup.scenario);
    assert_eq!(selected(&setup.scenario), "s1");
    setup.scenario.click(at.x, at.y);
    stable(&mut setup.scenario);
    setup.scenario.key("alt+down");
    stable(&mut setup.scenario);
    assert_eq!(selected(&setup.scenario), "s2");
}

#[test]
fn a_heading_entry_brings_its_heading_to_the_top_of_a_tall_panel() {
    let (mut setup, _fixture) = paged();
    setup.scenario.key("alt+g");
    let screen = stable(&mut setup.scenario);
    let index = setup
        .scenario
        .surface()
        .guide()
        .expect("guide")
        .entries
        .iter()
        .position(|entry| entry.id == "s1#loose-ends")
        .expect("the heading is an entry");
    let row = screen
        .find("Loose ends")
        .unwrap_or_else(|| panic!("the outline lists the heading:\n{}", screen.text()));
    setup.scenario.click(row.x, row.y);
    let screen = stable(&mut setup.scenario);
    let screen = if selected(&setup.scenario) == "s1#loose-ends" {
        screen
    } else {
        panic!("entry {index} not selected:\n{}", screen.text())
    };
    let text = screen.text();
    // The page's start scrolled out of the tall panel: its heading is at the top.
    assert!(!text.contains("Read this first."), "{text}");
    let lines: Vec<&str> = text.lines().collect();
    let heading = lines
        .iter()
        .rposition(|line| line.contains("Loose ends"))
        .expect("the heading shows");
    assert!(
        lines[..heading].iter().any(|line| line.contains("1.2")),
        "the section header names the heading entry above it:\n{text}"
    );
}
