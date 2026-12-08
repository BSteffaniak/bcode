use super::*;

/// Resolves the ids in `known`, positions against `listed`, and stores inline citations as
/// `new<n>`.
fn resolver<'a>(
    known: &'a [&'a str],
    listed: &'a [&'a str],
    stored: &'a mut Vec<CitationRequest>,
) -> impl FnMut(&CiteElement) -> Result<Option<String>, String> + 'a {
    move |cite| match cite {
        CiteElement::Id(id) => Ok(known.contains(&id.as_str()).then(|| id.clone())),
        CiteElement::Position(position) => listed
            .get(position - 1)
            .map(|id| Some((*id).to_owned()))
            .ok_or_else(|| format!("no citation {position}")),
        CiteElement::Inline(inline) => {
            stored.push(inline.request.clone());
            Ok(Some(format!("new{}", stored.len())))
        }
        CiteElement::Invalid(why) => Err(why.clone()),
    }
}

#[test]
fn citation_elements_name_ids_positions_or_inline_ranges() {
    let scanned = scan(
        "<p><bc-cite ref=\"c3\">a</bc-cite> <bc-cite ref=\"2\">b</bc-cite> \
         <bc-cite file=\"src/a.rs\" lines=\"10-20\" side=\"old\" quote=\"let x\" \
         relation=\"context\" data-x=\"ignored\">c</bc-cite> \
         <bc-cite path=\"b.rs\" line=\"7\">d</bc-cite> <bc-cite>e</bc-cite> \
         <bc-cite file=\"c.rs\" lines=\"x\">f</bc-cite> \
         <bc-cite file=\"c.rs\" lines=\"1\" side=\"up\">g</bc-cite></p>",
    );
    assert_eq!(scanned.cites[0], CiteElement::Id("c3".to_owned()));
    assert_eq!(scanned.cites[1], CiteElement::Position(2));
    let CiteElement::Inline(inline) = &scanned.cites[2] else {
        panic!("inline citation: {:?}", scanned.cites[2]);
    };
    assert_eq!(inline.request.path, "src/a.rs");
    assert_eq!(
        (inline.request.start_line, inline.request.end_line),
        (10, 20)
    );
    assert_eq!(inline.request.side, ReviewLineSide::Old);
    assert_eq!(inline.request.quote.as_deref(), Some("let x"));
    assert_eq!(
        inline.request.relation_hint,
        Some(CitationRelationHint::Context)
    );
    let CiteElement::Inline(single) = &scanned.cites[3] else {
        panic!("a path and one line cite that line");
    };
    assert_eq!((single.request.start_line, single.request.end_line), (7, 7));
    assert_eq!(single.request.side, ReviewLineSide::New, "new by default");
    for (index, why) in [
        (4, "needs ref"),
        (5, "not a line range"),
        (6, "not new or old"),
    ] {
        assert!(
            matches!(&scanned.cites[index], CiteElement::Invalid(message) if message.contains(why)),
            "{index}: {:?}",
            scanned.cites[index]
        );
    }
    assert_eq!(
        inline_requests("<bc-cite file=a.rs lines=1-2>x</bc-cite><bc-cite ref=c1>y</bc-cite>")
            .len(),
        1
    );
    assert_eq!(
        named_ids("<bc-cite ref=c1></bc-cite><bc-cite ref=2></bc-cite><bc-cite ref=c1>"),
        ["c1"]
    );
}

#[test]
fn resolving_rewrites_citations_to_ids_and_lists_them_with_their_parts() {
    let mut stored = Vec::new();
    let mut resolve_cite = resolver(&["c1", "c2"], &["c2"], &mut stored);
    let resolved = resolve(
        "<bc-section id=\"overview\" title=\"Overview\"><p>The bucket \
         <bc-cite ref=\"c1\" class=\"x\">refills</bc-cite>, then \
         <bc-cite file=\"net/a.rs\" lines=\"3-4\" quote=\"q\">drains</bc-cite>.</p>\
         <bc-section title=\"Inner\"><bc-cite ref=\"1\">again</bc-cite></bc-section>\
         </bc-section><bc-section id=\"later\"><bc-cite ref=\"c9\">unknown</bc-cite>\
         <a href=\"javascript:alert(1)\">x</a><bc-cite ref=\"c1\">open at the end",
        &mut resolve_cite,
    )
    .expect("resolves");
    drop(resolve_cite);
    assert_eq!(stored.len(), 1, "the inline citation is stored once");
    assert_eq!(resolved.citations, ["c1", "new1", "c2"], "first use first");
    assert!(
        resolved
            .body
            .contains("<bc-cite ref=\"c1\" class=\"x\">refills</bc-cite>"),
        "{}",
        resolved.body
    );
    assert!(
        resolved
            .body
            .contains("<bc-cite ref=\"new1\">drains</bc-cite>"),
        "an inline citation is stored by id, its range and quote dropped: {}",
        resolved.body
    );
    assert!(
        resolved
            .body
            .contains("<bc-cite ref=\"c9\">unknown</bc-cite>"),
        "an id the guide does not have stays as written for lint to name"
    );
    assert!(
        resolved
            .body
            .ends_with("<bc-cite ref=\"c1\">open at the end</bc-cite></bc-section>"),
        "elements left open are closed: {}",
        resolved.body
    );
    assert!(
        !resolved.body.contains("javascript"),
        "bodies are sanitized"
    );
    let parts: Vec<(&str, &str, Vec<&str>)> = resolved
        .parts
        .iter()
        .map(|part| {
            (
                part.id.as_str(),
                part.title.as_str(),
                part.citations.iter().map(String::as_str).collect(),
            )
        })
        .collect();
    assert_eq!(
        parts,
        [
            ("overview", "Overview", vec!["c1", "new1", "c2"]),
            ("part-2", "Inner", vec!["c2"]),
            ("later", "later", vec!["c1"]),
        ],
        "a citation belongs to every part enclosing it; parts without an id or title get one"
    );
    assert!(
        resolved
            .body
            .contains("<bc-section id=\"part-2\" title=\"Inner\">")
    );
}

#[test]
fn resolving_refuses_what_names_nothing() {
    let mut stored = Vec::new();
    let failures = [
        ("<bc-cite>x</bc-cite>", "needs ref"),
        ("<bc-cite ref=\"3\">x</bc-cite>", "no citation 3"),
        ("<bc-cite file=\"a.rs\">x</bc-cite>", "needs lines"),
        (
            "<bc-section id=\"a\"></bc-section><bc-section id=\"a\"></bc-section>",
            "two bc-section",
        ),
        ("<bc-section id=\"a b\"></bc-section>", "must be 1 to"),
    ];
    for (body, why) in failures {
        let error = resolve(body, &mut resolver(&[], &[], &mut stored)).expect_err(body);
        assert!(error.contains(why), "{body}: {error}");
    }
    assert_eq!(stored, Vec::<CitationRequest>::new(), "nothing was stored");
}

fn badge(id: &str) -> Option<CiteBadge> {
    (id == "c1").then(|| CiteBadge {
        text: "[1]✓".to_owned(),
        class: "verified",
    })
}

#[test]
fn rendering_turns_bridge_elements_into_links_with_badges() {
    let html = render(
        "<bc-section id=\"overview\" title=\"Overview\"><p><bc-cite ref=\"c1\">refills</bc-cite> \
         <bc-cite ref=\"c1\"></bc-cite> <bc-cite ref=\"c9\">gone</bc-cite> \
         <bc-file path=\"src/a b.rs\" line=\"4\">the file</bc-file> <bc-file path=\"x.rs\"></bc-file>\
         </p></bc-section>",
        &badge,
        CiteLinks::Bcode,
    );
    assert!(
        html.contains("<section class=\"bc-section\" id=\"overview\">"),
        "{html}"
    );
    assert!(
        html.contains(
            "<a class=\"bc-cite bc-verified\" href=\"bcode://cite?id=c1\">refills [1]✓</a>"
        ),
        "{html}"
    );
    assert!(
        html.contains("href=\"bcode://cite?id=c1\">[1]✓</a>"),
        "an empty citation shows its badge: {html}"
    );
    assert!(
        html.contains("<span class=\"bc-cite bc-unresolved\">gone</span>"),
        "an unknown citation shows its text: {html}"
    );
    assert!(
        html.contains("href=\"bcode://open?file=src/a%20b.rs&amp;line=4\">the file</a>"),
        "{html}"
    );
    assert!(
        html.contains(">x.rs</a>"),
        "an empty file link names its path: {html}"
    );
    let anchored = render("<bc-cite ref=\"c1\">x</bc-cite>", &badge, CiteLinks::Anchor);
    assert!(anchored.contains("href=\"#cite-c1\""), "{anchored}");
}

#[test]
fn link_targets_round_trip() {
    assert_eq!(
        cite_of_href(&cite_href("area-1.c2")).as_deref(),
        Some("area-1.c2")
    );
    assert_eq!(cite_of_href("bcode://cite?id="), None);
    assert_eq!(
        file_of_href(&file_href("dir/a b&c.rs", Some(9))),
        Some(("dir/a b&c.rs".to_owned(), Some(9)))
    );
    assert_eq!(
        file_of_href("bcode://open?file=a.rs"),
        Some(("a.rs".to_owned(), None))
    );
    assert_eq!(file_of_href("https://example.com"), None);
}

#[test]
fn text_for_markdown_keeps_citation_tokens_and_file_places() {
    let text = text_with_tokens(
        "<bc-section id=\"a\"><h2>Flow</h2><p>It <bc-cite ref=\"c1\">refills</bc-cite> in \
         <bc-file path=\"a.rs\" line=\"3\">the bucket</bc-file>; <bc-cite ref=\"c2\"></bc-cite>\
         </p></bc-section>",
    );
    assert_eq!(
        text,
        "Flow\nIt refills [[c1]] in the bucket (a.rs:3); [[c2]]"
    );
}
