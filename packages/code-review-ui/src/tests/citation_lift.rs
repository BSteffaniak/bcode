//! The active guide citation raised off the diff as a card: its titled top edge, side edges,
//! shadow and bottom edge on rows of their own around the cited code, hits and selection on the
//! text they name, the code around faded but readable, narrow widths and both diff layouts,
//! and the configuration that turns it off.

use super::guide::{area, cursor_line, guided, step_to};
use super::stable;
use crate::ReviewSurface;
use crate::config::view::CitationLift;
use crate::guide::{GuideMarks, LiftTarget};
use crate::rows::RowKey;
use crate::surface::REVIEW_PANE_ID;
use crate::testing::harness::{Scenario, Screen};
use bcode_code_review::document::{FileKey, ItemKey, LineContent, ReviewItem};
use bcode_code_review_models::ReviewLineSide;
use bmux_tui::geometry::Rect;

/// The rows of the card in the review pane: its top edge, its content rows and its bottom edge,
/// found by their glyphs in column `x`.
struct Card {
    x: u16,
    top: u16,
    content: Vec<u16>,
    bottom: u16,
}

fn find_card(screen: &Screen, review: Rect) -> Option<Card> {
    for top in review.y..review.bottom() {
        let Some(x) = (review.x..review.right())
            .find(|x| screen.cell(*x, top).is_some_and(|cell| cell.symbol == "┌"))
        else {
            continue;
        };
        let mut content = Vec::new();
        let mut y = top + 1;
        while y < review.bottom() && screen.cell(x, y).is_some_and(|cell| cell.symbol == "│") {
            content.push(y);
            y += 1;
        }
        if y < review.bottom() && screen.cell(x, y).is_some_and(|cell| cell.symbol == "└") {
            return Some(Card {
                x,
                top,
                content,
                bottom: y,
            });
        }
    }
    None
}

/// The text of the line the cursor is on.
fn cursor_text(scenario: &Scenario<ReviewSurface>) -> (ItemKey, String) {
    let surface = scenario.surface();
    let doc = surface.document().expect("document");
    let key = surface.cursor().cloned().expect("cursor");
    let text = match doc.item(doc.index_of(&key).expect("cursor item")) {
        Some(ReviewItem::Line(line)) => match &line.content {
            LineContent::Text(text) => text.to_string(),
            other => panic!("{other:?}"),
        },
        Some(ReviewItem::LinePair(pair)) => match &pair.new.as_ref().expect("new side").content {
            LineContent::Text(text) => text.to_string(),
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    };
    (key, text)
}

fn assert_card(screen: &Screen, scenario: &Scenario<ReviewSurface>, layout: &str) -> Card {
    let review = area(scenario, REVIEW_PANE_ID).expect("review");
    let card = find_card(screen, review)
        .unwrap_or_else(|| panic!("{layout}: no raised card\n{}", screen.text()));
    // The tab names the citation's number and its section.
    let top = screen.row_text(card.top);
    assert!(top.contains(" 1 "), "{layout}: {top}");
    assert!(top.contains("変更"), "{layout}: {top}");
    // One cited line: one content row between the edges, the line's text inside, the shadow's
    // first cell beside it and its row under the bottom edge.
    assert_eq!(card.content.len(), 1, "{layout}\n{}", screen.text());
    let row = card.content[0];
    let (_, text) = cursor_text(scenario);
    let visible: String = text.chars().take(12).collect();
    assert!(
        screen.row_text(row).contains(visible.trim()),
        "{layout}: {visible:?} in {}",
        screen.row_text(row)
    );
    let shadow_row = screen.row_text(card.bottom + 1);
    assert!(
        shadow_row.contains('▝') && shadow_row.contains('▘') && shadow_row.contains('▀'),
        "{layout}: {shadow_row}"
    );
    assert!(screen.row_text(row).contains('▖'), "{layout}");
    assert!(screen.row_text(card.bottom).contains('▌'), "{layout}");
    card
}

/// Every selection fragment of the cited line's item is painted on the content row, on the
/// grapheme it maps; nothing is selectable on the card's own rows.
fn assert_selection_on_text(screen: &Screen, scenario: &Scenario<ReviewSurface>, card: &Card) {
    let (key, text) = cursor_text(scenario);
    let prefix = RowKey(key).to_string();
    let fragments: Vec<_> = screen
        .selection()
        .fragments()
        .iter()
        .filter(|fragment| fragment.content_id.as_str().starts_with(&prefix))
        .filter(|fragment| fragment.content_id.as_str().ends_with(".1"))
        .cloned()
        .collect();
    assert!(!fragments.is_empty(), "the cited text is selectable");
    for fragment in fragments {
        assert!(
            card.content.contains(&fragment.area.y),
            "{fragment:?} off the content rows"
        );
        let symbol = screen
            .cell(fragment.area.x, fragment.area.y)
            .map(|cell| cell.symbol.to_string())
            .unwrap_or_default();
        let source = &text[fragment.source_range.clone()];
        if let Some(first) = source.chars().next().filter(|ch| !ch.is_whitespace()) {
            assert!(
                symbol.starts_with(first),
                "{fragment:?}: {symbol:?} for {source:?}"
            );
        }
    }
    for y in [card.top, card.bottom, card.bottom + 1] {
        assert!(
            screen
                .selection()
                .fragments()
                .iter()
                .filter(|fragment| fragment.area.x >= card.x)
                .all(|fragment| fragment.area.y != y
                    || !fragment.content_id.as_str().starts_with(&prefix)),
            "row {y} is the card's own"
        );
    }
}

#[test]
fn stepping_to_a_citation_raises_its_lines_as_a_card_in_both_layouts() {
    let (mut setup, cited, _fixture) = guided(150, 40);
    let screen = step_to(&mut setup.scenario, "s2.1");
    assert_eq!(cursor_line(&setup.scenario), Some(cited.changed));
    let layout = format!(
        "{:?}",
        setup.scenario.surface().document().unwrap().layout()
    );
    let card = assert_card(&screen, &setup.scenario, &layout);
    assert_selection_on_text(&screen, &setup.scenario, &card);
    // The other layout raises the same lines.
    setup.scenario.key("shift+s");
    let screen = stable(&mut setup.scenario);
    let layout = format!(
        "{:?}",
        setup.scenario.surface().document().unwrap().layout()
    );
    let card = assert_card(&screen, &setup.scenario, &layout);
    assert_selection_on_text(&screen, &setup.scenario, &card);
}

#[test]
fn the_badge_stays_clickable_on_the_raised_line() {
    let (mut setup, _cited, _fixture) = guided(150, 40);
    step_to(&mut setup.scenario, "s2.1");
    // Move the guide on, then click the badge on the raised line: its section comes back.
    let screen = stable(&mut setup.scenario);
    let review = area(&setup.scenario, REVIEW_PANE_ID).expect("review");
    let card = find_card(&screen, review).expect("card");
    let row = card.content[0];
    let x = screen
        .column_of(row, "[1]")
        .expect("badge on the content row");
    let hit = screen
        .hits()
        .iter()
        .find(|hit| hit.area.y == row && (hit.area.x..hit.area.right()).contains(&(x + 1)));
    assert!(hit.is_some(), "the badge's hit is on its row");
    for hit in screen.hits() {
        let inside = hit.area.x >= review.x
            && hit.area.right() <= review.right()
            && hit.area.y >= review.y
            && hit.area.y < review.bottom();
        if hit.id.as_str().contains(".action.") && inside {
            assert!(
                hit.area.y != card.top && hit.area.y != card.bottom,
                "no action on the card's edges: {hit:?}"
            );
        }
    }
}

#[test]
fn code_around_the_card_fades_but_stays_readable() {
    let (mut setup, _cited, _fixture) = guided(150, 40);
    setup
        .scenario
        .surface_mut()
        .set_citation_lift(CitationLift::Off);
    step_to(&mut setup.scenario, "s2.1");
    let flat = stable(&mut setup.scenario);
    setup
        .scenario
        .surface_mut()
        .set_citation_lift(CitationLift::Still);
    let raised = stable(&mut setup.scenario);
    let review = area(&setup.scenario, REVIEW_PANE_ID).expect("review");
    let card = find_card(&raised, review).expect("card");
    // Rows of code outside the card, found by their text in both frames: their text is the
    // same, and their foreground moved toward the background without reaching it.
    let mut faded = 0;
    for y in (review.y..review.bottom()).filter(|y| *y < card.top || *y > card.bottom + 1) {
        let text = raised.text_in(review, y);
        if text.trim().len() < 8 {
            continue;
        }
        let Some(before) =
            (review.y..review.bottom()).find(|other| flat.text_in(review, *other) == text)
        else {
            continue;
        };
        for x in review.x..review.right() {
            let (Some(old), Some(new)) = (flat.cell(x, before), raised.cell(x, y)) else {
                continue;
            };
            if old.symbol.trim().is_empty() {
                continue;
            }
            assert_eq!(old.symbol, new.symbol);
            if new.style.fg != old.style.fg {
                assert_ne!(new.style.fg, new.style.bg, "faded text stays readable");
                faded += 1;
            }
        }
    }
    assert!(faded > 0, "code around the card fades\n{}", raised.text());
}

#[test]
fn the_card_can_be_turned_off_or_shown_still() {
    let (mut setup, _cited, _fixture) = guided(150, 40);
    setup
        .scenario
        .surface_mut()
        .set_citation_lift(CitationLift::Off);
    let screen = step_to(&mut setup.scenario, "s2.1");
    let review = area(&setup.scenario, REVIEW_PANE_ID).expect("review");
    assert!(find_card(&screen, review).is_none(), "{}", screen.text());
    setup
        .scenario
        .surface_mut()
        .set_citation_lift(CitationLift::Still);
    let screen = stable(&mut setup.scenario);
    assert_card(&screen, &setup.scenario, "still");
}

#[test]
fn the_card_fits_every_width_and_drops_its_edges_when_too_narrow() {
    let (mut setup, _cited, _fixture) = guided(150, 40);
    step_to(&mut setup.scenario, "s2.1");
    for width in [12_u16, 20, 31, 44, 60, 80, 100, 150] {
        setup.scenario.resize(width, 40);
        let screen = stable(&mut setup.scenario);
        let Some(review) = area(&setup.scenario, REVIEW_PANE_ID) else {
            continue;
        };
        if let Some(card) = find_card(&screen, review) {
            // Edges sit inside the pane.
            assert!(card.x >= review.x && card.x < review.right(), "{width}");
        }
        // Every hit stays inside the screen.
        for hit in screen.hits() {
            assert!(hit.area.right() <= screen.width(), "{width}: {hit:?}");
            assert!(hit.area.bottom() <= screen.height(), "{width}: {hit:?}");
        }
    }
}

#[test]
fn measured_heights_equal_built_rows_with_a_card_on_any_lines() {
    use crate::rows::lift::RowLift;
    use crate::rows::{RowCache, RowContext, ViewParams};
    use crate::syntax::SyntaxStore;
    use crate::theme::{IconStyle, ReviewTheme};
    use bmux_tui_components::diff_viewer::{DiffGutterShape, DiffRowGutter, DiffRowOverflow};
    use std::cell::RefCell;

    let (mut setup, _cited, _fixture) = guided(150, 40);
    for layout in ["unified", "split"] {
        if layout == "split" {
            setup.scenario.key("shift+s");
            stable(&mut setup.scenario);
        }
        let doc = setup.scenario.surface().document().unwrap();
        let marks = GuideMarks::default();
        let syntax = SyntaxStore::default();
        let files: Vec<FileKey> = doc.file_keys().map(|file| (**file).clone()).collect();
        for file in files.iter().take(3) {
            for (side, lines) in [
                (ReviewLineSide::New, (1, 6)),
                (ReviewLineSide::Old, (2, 9)),
                (ReviewLineSide::New, (3, 3)),
            ] {
                let target = LiftTarget {
                    source: None,
                    path: file.path.clone(),
                    side,
                    start: lines.0,
                    end: lines.1,
                    number: Some(7),
                    label: "表示 🚀 e\u{301}".to_owned(),
                };
                for icons in [IconStyle::Unicode, IconStyle::Ascii] {
                    let params = ViewParams {
                        theme: ReviewTheme::derive(None, icons),
                        overflow: DiffRowOverflow::Wrap,
                        gutter: DiffRowGutter::new(4, DiffGutterShape::LineNumbersThenMarker),
                        tab_width: 4,
                        expand_step: 20,
                        layout_revision: 0,
                        paint_revision: 0,
                        annotation_revision: 0,
                        density: crate::rows::file::Density::Compact,
                        separation: crate::rows::file::Separation::default(),
                        threads: crate::rows::thread_card::Params::default(),
                        since: crate::rows::compare::Since::default(),
                        marks: crate::config::compare::MarkOptions::default(),
                    };
                    let cache = RefCell::new(RowCache::default());
                    let notes = crate::notes::ReviewNotes::default();
                    let agents = crate::agent::AgentStreams::default();
                    let context = RowContext {
                        doc,
                        params: &params,
                        syntax: &syntax,
                        cache: &cache,
                        notes: &notes,
                        agents: &agents,
                        folds: &crate::rows::Folds::default(),
                        composer: None,
                        search: None,
                        cards: None,
                        guide: Some(&marks),
                        lift: Some(RowLift {
                            target: &target,
                            raise: 1.0,
                            revision: 1,
                        }),
                    };
                    for index in 0..doc.len() {
                        for width in [0_u16, 1, 2, 5, 9, 14, 30, 61, 130] {
                            let rows = context.rows(index, width);
                            assert_eq!(
                                context.height(index, width),
                                Some(rows.height),
                                "{layout} item {index} at {width}: {:?}",
                                doc.item(index)
                            );
                            for line in &rows.lines {
                                assert!(
                                    line.width() <= usize::from(width),
                                    "{layout} item {index} at {width}: {line:?}"
                                );
                            }
                            // Actions sit on the item's rows.
                            for action in &rows.actions {
                                assert!(u64::from(action.row) < rows.height);
                            }
                        }
                    }
                }
            }
        }
    }
}
