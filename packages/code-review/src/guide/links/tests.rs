//! The link grammar and its resolution against a two-layer stack.

use super::fixture::{A, B, C, stack};
use super::*;

fn file(path: &str) -> FileLink {
    FileLink {
        path: path.to_owned(),
        ..FileLink::default()
    }
}

fn context() -> LinkContext {
    LinkContext {
        repositories: ["Acme/Widgets".to_owned()].into(),
        source_repositories: BTreeMap::new(),
        pages: ["overview".to_owned(), "layers".to_owned()].into(),
    }
}

fn resolved(href: &str) -> Resolution {
    resolve(&stack(), &context(), &parse_href(href))
}

/// The source, path, side and lines a link checks, or what else it resolved to.
fn cite(href: &str) -> (String, String, ReviewLineSide, u32, u32) {
    match resolved(href) {
        Resolution::Cite { request, .. } => (
            request.source.unwrap_or_default(),
            request.path,
            request.side,
            request.start_line,
            request.end_line,
        ),
        other => panic!("{href} resolved to {other:?}"),
    }
}

fn broken_code(href: &str) -> &'static str {
    match resolved(href) {
        Resolution::Broken { code, .. } => code,
        other => panic!("{href} resolved to {other:?}"),
    }
}

#[test]
fn file_links_parse_every_range_shape() {
    for (href, lines) in [
        ("src/retry.rs#L4", Some((4, 4))),
        ("src/retry.rs#L4-L9", Some((4, 9))),
        ("src/retry.rs#L4-9", Some((4, 9))),
        ("src/retry.rs#L4:L9", Some((4, 9))),
        ("src/retry.rs#L4C3-L9C12", Some((4, 9))),
        ("./src/retry.rs#l4", Some((4, 4))),
        ("/src/retry.rs", None),
    ] {
        assert_eq!(
            parse_href(href),
            LinkTarget::File(FileLink {
                lines,
                ..file("src/retry.rs")
            }),
            "{href}"
        );
    }
    assert_eq!(parse_href("src/retry.rs#L0"), LinkTarget::External);
    assert_eq!(parse_href("guide.html#install"), LinkTarget::External);
    assert_eq!(parse_href("../outside.rs#L1"), LinkTarget::External);
    assert_eq!(
        parse_href("src/a%20b.rs"),
        LinkTarget::File(file("src/a b.rs"))
    );
}

#[test]
fn revisions_sides_and_layers_parse_from_the_path_query_and_fragment() {
    assert_eq!(
        parse_href("src/retry.rs@bbbbbbb#L2-L3"),
        LinkTarget::File(FileLink {
            lines: Some((2, 3)),
            revision: Some("bbbbbbb".to_owned()),
            ..file("src/retry.rs")
        })
    );
    for href in [
        "src/retry.rs@base#L2",
        "src/retry.rs#L2?side=old",
        "src/retry.rs?side=old#L2",
    ] {
        assert_eq!(
            parse_href(href),
            LinkTarget::File(FileLink {
                lines: Some((2, 2)),
                side: Some(ReviewLineSide::Old),
                ..file("src/retry.rs")
            }),
            "{href}"
        );
    }
    assert_eq!(
        parse_href("src/retry.rs?pr=101#L2"),
        LinkTarget::File(FileLink {
            lines: Some((2, 2)),
            layer: Some("101".to_owned()),
            ..file("src/retry.rs")
        })
    );
    // An `@` starting a path segment is part of the path.
    assert_eq!(
        parse_href("node_modules/@types/node/index.d.ts"),
        LinkTarget::File(file("node_modules/@types/node/index.d.ts"))
    );
}

#[test]
fn layer_page_anchor_and_external_links_parse() {
    let layer = |number, github: Option<&str>| LinkTarget::Layer {
        number,
        github: github.map(str::to_owned),
    };
    assert_eq!(parse_href("#69203"), layer(69203, None));
    assert_eq!(parse_href("pr:69203"), layer(69203, None));
    assert_eq!(
        parse_href("https://github.com/acme/widgets/pull/69203/files#diff-1"),
        layer(69203, Some("acme/widgets"))
    );
    assert_eq!(
        parse_href("#retry-policy"),
        LinkTarget::Anchor("retry-policy".to_owned())
    );
    assert_eq!(
        parse_href("page:layers#l101"),
        LinkTarget::Page {
            page_id: "layers".to_owned(),
            anchor: Some("l101".to_owned()),
        }
    );
    assert_eq!(
        parse_href("page:overview"),
        LinkTarget::Page {
            page_id: "overview".to_owned(),
            anchor: None,
        }
    );
    for href in [
        "https://example.com/a.rs#L1",
        "mailto:a@b.c",
        "bcode://open?file=a",
        "//cdn.example.com/x.js",
        "",
    ] {
        assert_eq!(parse_href(href), LinkTarget::External, "{href}");
    }
    assert_eq!(
        parse_href("https://github.com/acme/widgets/blob/main/src/retry.rs#L3-L4"),
        LinkTarget::File(FileLink {
            lines: Some((3, 4)),
            github: Some("acme/widgets".to_owned()),
            ..file("main/src/retry.rs")
        })
    );
}

#[test]
fn the_new_side_reads_the_topmost_layer_and_the_old_side_the_bottom_one() {
    assert_eq!(
        cite("src/retry.rs#L25"),
        (
            "l102".to_owned(),
            "src/retry.rs".to_owned(),
            ReviewLineSide::New,
            25,
            25
        )
    );
    assert_eq!(
        cite("src/retry.rs@base#L2"),
        (
            "l101".to_owned(),
            "src/retry.rs".to_owned(),
            ReviewLineSide::Old,
            2,
            2
        )
    );
    assert_eq!(cite("src/retry.rs?layer=101#L2").0, "l101");
    assert_eq!(cite("src/retry.rs?pr=%23101#L2").0, "l101");
    assert_eq!(cite("src/retry.rs?source=l101#L2").0, "l101");
    // A file only one layer changes reads that layer; an unchanged one the primary source.
    assert_eq!(cite("src/parse/lib.rs#L1").0, "l102");
    assert_eq!(cite("README.md#L1-L2").0, "l101");
}

#[test]
fn pinned_revisions_select_their_source_and_side() {
    // B is #101's head and #102's base: the head wins, unless the old side is asked for.
    assert_eq!(cite(&format!("src/retry.rs@{}#L3", &B[..7])).0, "l101");
    assert_eq!(
        cite(&format!("src/retry.rs@{}#L3", &B[..7])).2,
        ReviewLineSide::New
    );
    let old = cite(&format!("src/retry.rs@{}?side=old#L3", &B[..9]));
    assert_eq!((old.0.as_str(), old.2), ("l102", ReviewLineSide::Old));
    // A is only a base; C only a head.
    assert_eq!(cite(&format!("src/retry.rs@{A}#L3")).2, ReviewLineSide::Old);
    assert_eq!(cite(&format!("src/retry.rs@{}#L3", &C[..7])).0, "l102");
    // Labels and numbers name a layer's head.
    assert_eq!(cite("src/retry.rs@%23101#L3").0, "l101");
    assert_eq!(
        broken_code("src/retry.rs@deadbeef#L3"),
        LINK_UNKNOWN_REVISION
    );
    assert_eq!(broken_code("src/retry.rs?layer=999#L3"), LINK_UNKNOWN_LAYER);
}

#[test]
fn github_permalinks_resolve_only_for_the_reviews_repository() {
    let href = format!(
        "https://github.com/acme/widgets/blob/{}/src/retry.rs#L3-L4",
        &C[..10]
    );
    assert_eq!(
        cite(&href),
        (
            "l102".to_owned(),
            "src/retry.rs".to_owned(),
            ReviewLineSide::New,
            3,
            4
        )
    );
    // A ref with a slash: the longest prefix naming a revision is the ref.
    let mut review = stack();
    review.sources[1].label = "feature/retry".to_owned();
    let target = parse_href("https://github.com/acme/widgets/blob/feature/retry/src/retry.rs#L1");
    let Resolution::Cite { request, .. } = resolve(&review, &context(), &target) else {
        panic!("not a citation");
    };
    assert_eq!(
        (request.source.as_deref(), request.path.as_str()),
        (Some("l102"), "src/retry.rs")
    );
    assert_eq!(
        resolved("https://github.com/other/repo/blob/main/src/retry.rs#L3"),
        Resolution::Keep
    );
    assert_eq!(
        broken_code("https://github.com/acme/widgets/blob/main/src/retry.rs#L3"),
        LINK_UNKNOWN_REF
    );
}

#[test]
fn paths_complete_to_a_unique_changed_file_and_ambiguity_is_broken() {
    let Resolution::Cite {
        request,
        completed_from,
    } = resolved("lib.rs#L2")
    else {
        panic!("not a citation");
    };
    assert_eq!(request.path, "src/parse/lib.rs");
    assert_eq!(completed_from.as_deref(), Some("lib.rs"));
    let mut review = stack();
    review.files.get_mut("l101").expect("layer").push(DiffFile {
        path: "src/other/lib.rs".to_owned(),
        old_path: None,
        status: bcode_code_review_models::ReviewFileStatus::Added,
        old_blob: None,
        new_blob: None,
    });
    let resolution = resolve(&review, &context(), &parse_href("lib.rs#L2"));
    assert!(
        matches!(
            resolution,
            Resolution::Broken {
                code: LINK_AMBIGUOUS_PATH,
                ..
            }
        ),
        "{resolution:?}"
    );
}

#[test]
fn rangeless_links_name_files_and_unknown_plain_paths_stay_links() {
    assert_eq!(
        resolved("src/parse/lib.rs"),
        Resolution::File {
            source_id: "l102".to_owned(),
            path: "src/parse/lib.rs".to_owned(),
            side: ReviewLineSide::New,
            completed_from: None,
        }
    );
    assert_eq!(resolved("docs/elsewhere.md"), Resolution::Keep);
    assert_eq!(broken_code("docs/elsewhere.md@base"), LINK_PATH_NOT_FOUND);
    // A range of a missing file is still checked, so the check reports where it is not.
    assert!(matches!(
        resolved("docs/elsewhere.md#L1"),
        Resolution::Cite { .. }
    ));
}

#[test]
fn layers_and_pages_resolve_against_the_review_and_guide() {
    assert_eq!(
        resolved("#102"),
        Resolution::Layer {
            number: 102,
            source_id: "l102".to_owned(),
        }
    );
    assert_eq!(
        resolved("https://github.com/ACME/widgets/pull/101"),
        Resolution::Layer {
            number: 101,
            source_id: "l101".to_owned(),
        }
    );
    assert_eq!(resolved("#999"), Resolution::Keep);
    assert_eq!(
        resolved("https://github.com/other/repo/pull/101"),
        Resolution::Keep
    );
    assert_eq!(
        resolved("page:layers#l101"),
        Resolution::Page {
            page_id: "layers".to_owned(),
            anchor: Some("l101".to_owned()),
        }
    );
    assert_eq!(broken_code("page:missing"), LINK_UNKNOWN_PAGE);
    assert_eq!(
        resolved("#retry-policy"),
        Resolution::Anchor("retry-policy".to_owned())
    );
}

#[test]
fn a_pull_request_link_names_the_layer_of_its_own_repository() {
    let context = LinkContext {
        repositories: ["acme/widgets".to_owned(), "acme/gadgets".to_owned()].into(),
        source_repositories: [("l101".to_owned(), "acme/widgets".to_owned())].into(),
        pages: BTreeSet::new(),
    };
    let link = |href: &str| resolve(&stack(), &context, &parse_href(href));

    assert!(matches!(
        link("https://github.com/acme/widgets/pull/101"),
        Resolution::Layer { number: 101, .. }
    ));
    assert_eq!(
        link("https://github.com/acme/gadgets/pull/101"),
        Resolution::Keep
    );
}
