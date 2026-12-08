//! What links of laid-out guide bodies do, where parts start, and how live bodies take input.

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
    let Shown::Ready(rendering) = html.shown(&body, 40, false, &|task| task()) else {
        panic!("laid out at once");
    };
    let snapshot = &rendering.snapshot;
    let row = anchor_row(snapshot, "later").expect("the part is anchored");
    assert!(row > 0, "the part starts below the intro");
    assert_eq!(anchor_row(snapshot, "missing"), None);
    let link = snapshot.links.first().expect("the citation is a link");
    let cell = link.rects[0];
    assert_eq!(
        link_at(snapshot, CellPoint::new(cell.col, cell.row)),
        Some(BodyLink::Citation("c1".to_owned()))
    );
    assert_eq!(link_at(snapshot, CellPoint::new(0, 0)), None);
}

fn body(html: &str) -> HtmlBody {
    HtmlBody::new("s1", html, &|_: &str| None, None)
}

fn laid_out(html: &GuideHtml, body: &HtmlBody) -> (RenderKey, PageRendering) {
    let Shown::Ready(rendering) = html.shown(body, 40, true, &|task| task()) else {
        panic!("laid out at once");
    };
    (
        RenderKey {
            body: body.key.clone(),
            width: 40,
            dark: true,
        },
        rendering,
    )
}

fn text_of(rendering: &PageRendering) -> String {
    rendering
        .snapshot
        .runs
        .iter()
        .map(|run| run.text.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn a_scripted_body_takes_clicks_and_shows_what_its_script_did() {
    let html = GuideHtml::with(Some(bmux_html::HtmlEngine::simulator()));
    let body = body(
        "<p>Count <b id=\"n\">0</b></p><button id=\"go\" \
         onclick=\"var n=document.getElementById('n');n.textContent=String(Number(n.textContent)+1);\">\
         Add</button>",
    );
    let (key, rendering) = laid_out(&html, &body);
    assert!(html.is_live(&key), "a body with a script takes input");
    let button = rendering
        .snapshot
        .runs
        .iter()
        .find(|run| run.text.contains("Add"))
        .expect("the button is painted")
        .origin;
    let generation = html.generation();
    html.input(key, InputEvent::Click { point: button }, &|task| task());
    assert!(html.generation() > generation, "the job landed");
    let (_, after) = laid_out(&html, &body);
    assert!(text_of(&after).contains('1'), "{}", text_of(&after));
}

#[test]
fn links_the_user_activates_in_a_live_body_become_guide_activations() {
    let html = GuideHtml::with(Some(bmux_html::HtmlEngine::simulator()));
    let body = body(
        "<p><a id=\"c\" href=\"bcode://cite?id=c1\">the cap</a></p><script>var ready = 1;</script>",
    );
    let (key, rendering) = laid_out(&html, &body);
    assert!(html.is_live(&key));
    let link = rendering.snapshot.links.first().expect("a link").rects[0];
    html.focus(Some(key.clone()));
    html.input(
        key,
        InputEvent::Click {
            point: CellPoint::new(link.col, link.row),
        },
        &|task| task(),
    );
    assert_eq!(
        html.take_activations(),
        [GuideActivation::Link(BodyLink::Citation("c1".to_owned()))]
    );
    assert!(html.take_activations().is_empty(), "taken once");
}

#[test]
fn a_body_without_scripts_or_controls_follows_links_without_taking_input() {
    let html = GuideHtml::with(Some(bmux_html::HtmlEngine::simulator()));
    let body = body("<p><a href=\"bcode://cite?id=c1\">the cap</a></p>");
    let (key, _) = laid_out(&html, &body);
    assert!(!html.is_live(&key));
}
