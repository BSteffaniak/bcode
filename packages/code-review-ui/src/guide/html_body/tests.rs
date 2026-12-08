//! What links of laid-out guide bodies do, and where parts start.

use super::*;

#[test]
fn links_name_citations_files_or_web_addresses() {
    assert_eq!(
        link_target("bcode://cite?id=c3"),
        Some(BodyLink::Citation("c3".to_owned()))
    );
    assert_eq!(
        link_target("bcode://open?file=src/a%20b.rs&line=4"),
        Some(BodyLink::File("src/a b.rs".to_owned(), Some(4)))
    );
    assert_eq!(
        link_target(" https://example.com/x "),
        Some(BodyLink::Web("https://example.com/x".to_owned()))
    );
    for inert in [
        "#part",
        "javascript:alert(1)",
        "bcode://other",
        "file:///etc/passwd",
    ] {
        assert_eq!(link_target(inert), None, "{inert}");
    }
}

#[test]
fn parts_start_at_their_anchor_and_links_are_found_by_cell() {
    let engine = bmux_html::HtmlEngine::simulator();
    let html = GuideHtml::with(Some(engine));
    let body = HtmlBody::new(
        "s1",
        "<p>intro</p><bc-section id=\"later\" title=\"Later\"><p>See \
         <bc-cite ref=\"c1\">this</bc-cite></p></bc-section>",
        &|id: &str| {
            (id == "c1").then(|| bcode_code_review::guide::html::CiteBadge {
                text: "[1]".to_owned(),
                class: "verified",
            })
        },
        Some("later".to_owned()),
    );
    assert!(body.text.contains("See this [1]"), "{}", body.text);
    let Shown::Ready(snapshot) = html.shown(&body, 40, false, &|task| task()) else {
        panic!("laid out at once");
    };
    let row = anchor_row(&snapshot, "later").expect("the part is anchored");
    assert!(row > 0, "the part starts below the intro");
    assert_eq!(anchor_row(&snapshot, "missing"), None);
    let link = snapshot.links.first().expect("the citation is a link");
    let cell = link.rects[0];
    assert_eq!(
        link_at(&snapshot, CellPoint::new(cell.col, cell.row)),
        Some(BodyLink::Citation("c1".to_owned()))
    );
    assert_eq!(link_at(&snapshot, CellPoint::new(0, 0)), None);
}
