//! The comment gutter: cards anchored at a line stand behind a marker in the diff's lane, and
//! show under the line by a click, `space`, a jump or a motion, or by themselves when written
//! or replied to by someone else.

use super::interaction::{Setup, added_line, cursor, find, fixture, index_of, move_to};
use super::stable;
use crate::ReviewSurface;
use crate::config::conversation::{ConversationConfig, ThreadPlacement};
use crate::testing::backend::TestBackend;
use crate::testing::fixture::GitFixture;
use crate::testing::harness::{Scenario, Screen};
use bcode_code_review::document::{ItemKey, ReviewItem};
use bcode_code_review_models::{ReviewWorkspace, UpdateReviewWorkspaceRequest};
use std::sync::Arc;
use std::time::Duration;

/// A durable review opened at `width` x `height` with `config` for threads, and the repository
/// it reviews (kept for the test's life).
fn setup_with(config: ConversationConfig, width: u16, height: u16) -> (GitFixture, Setup) {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default().with_conversation_config(config));
    let workspace = ReviewWorkspace {
        id: "gutter-review".to_owned(),
        ..ReviewWorkspace::from_target(
            fixture.root().to_path_buf(),
            crate::testing::fixture_branch_compare(),
        )
    };
    let _ = backend.call_now(UpdateReviewWorkspaceRequest {
        repo_path: workspace.repo_root.clone(),
        workspace: workspace.clone(),
        base: None,
    });
    let surface = super::interaction::build(&backend, &workspace, Duration::ZERO);
    let mut scenario = Scenario::new(surface, width, height);
    stable(&mut scenario);
    let setup = Setup {
        scenario,
        backend,
        workspace,
    };
    (fixture, setup)
}

/// Comment `text` on the first added line and return that line's key.
fn comment_on_added_line(setup: &mut Setup, text: &str) -> ItemKey {
    let index = find(&setup.scenario, 0, added_line);
    move_to(&mut setup.scenario, index);
    let line = cursor(&setup.scenario);
    setup.scenario.key("c");
    setup.scenario.paste(text);
    setup.scenario.key("ctrl+s");
    stable(&mut setup.scenario);
    line
}

fn threads(scenario: &Scenario<ReviewSurface>) -> Vec<ItemKey> {
    let doc = scenario.surface().document().expect("document");
    (0..doc.len())
        .filter_map(|index| doc.item(index))
        .filter(|item| matches!(item, ReviewItem::Thread(_)))
        .map(ReviewItem::key)
        .collect()
}

/// The cards in the document: threads and AI answers.
fn cards(scenario: &Scenario<ReviewSurface>) -> Vec<ItemKey> {
    let doc = scenario.surface().document().expect("document");
    (0..doc.len())
        .filter_map(|index| doc.item(index))
        .filter(|item| matches!(item, ReviewItem::Thread(_) | ReviewItem::AgentThread(_)))
        .map(ReviewItem::key)
        .collect()
}

/// Where a line's (or file header's) gutter marker for `count` cards is painted: the rightmost
/// such text on screen (a file header also counts its threads with the icon, further left).
fn marker(screen: &Screen, count: usize) -> (u16, u16) {
    let text = format!("💬{count}");
    (0..screen.height())
        .filter_map(|y| screen.last_column_of(y, &text).map(|x| (x, y)))
        .max()
        .unwrap_or_else(|| panic!("no {text} marker:\n{}", screen.text()))
}

/// The row of the commented line (the fixture's first added line).
fn line_row(screen: &Screen) -> String {
    (0..screen.height())
        .map(|y| screen.row_text(y))
        .find(|row| row.contains("[submodule"))
        .unwrap_or_else(|| panic!("no commented line:\n{}", screen.text()))
}

#[test]
fn a_line_s_cards_show_and_hide_behind_its_gutter_marker() {
    let (fixture, mut setup) = setup_with(ConversationConfig::default(), 120, 40);
    let line = comment_on_added_line(&mut setup, "Check this");
    // Written here, the thread shows under its line, and the line's marker is in the gutter.
    let shown = threads(&setup.scenario);
    assert_eq!(shown.len(), 1);
    let screen = stable(&mut setup.scenario);
    assert!(screen.contains("Check this"), "{}", screen.text());
    let (x, y) = marker(&screen, 1);
    // The marker sits at the right end of the line's row, in the lane every row reserves.
    assert!(
        line_row(&screen).trim_end().contains("💬1"),
        "{}",
        screen.text()
    );
    assert!(x > 100, "{x}\n{}", screen.text());
    // `space` on the line hides the card; the marker stays.
    let at = index_of(&setup.scenario, &line);
    move_to(&mut setup.scenario, at);
    setup.scenario.key("space");
    let screen = stable(&mut setup.scenario);
    assert_eq!(threads(&setup.scenario), []);
    assert!(!screen.contains("Check this"), "{}", screen.text());
    assert_eq!(marker(&screen, 1), (x, y));
    assert_eq!(
        cursor(&setup.scenario),
        line,
        "the cursor stays on the line"
    );
    // Saved with the review: reopened, the card stays behind the marker.
    let saved = setup.scenario.surface().presentation();
    assert!(saved.shown_threads.is_empty(), "{saved:?}");
    let mut again = super::interaction::setup_with_backend(&fixture, &setup, 120, 40);
    assert_eq!(threads(&again.scenario), []);
    // A click on the marker shows it again, and again hides it.
    let screen = stable(&mut again.scenario);
    let (x, y) = marker(&screen, 1);
    again.scenario.click(x, y);
    let screen = stable(&mut again.scenario);
    assert_eq!(threads(&again.scenario).len(), 1);
    assert!(screen.contains("Check this"), "{}", screen.text());
    let (x, y) = marker(&screen, 1);
    again.scenario.click(x, y);
    stable(&mut again.scenario);
    assert_eq!(threads(&again.scenario), []);
}

#[test]
fn a_thread_motion_shows_the_cards_it_lands_on() {
    let (_fixture, mut setup) = setup_with(ConversationConfig::default(), 120, 40);
    let line = comment_on_added_line(&mut setup, "Behind the marker");
    let at = index_of(&setup.scenario, &line);
    move_to(&mut setup.scenario, at);
    setup.scenario.key("space");
    stable(&mut setup.scenario);
    assert_eq!(threads(&setup.scenario), []);
    // From the top, the next thread is the hidden one: it shows and the cursor is on it.
    move_to(&mut setup.scenario, 0);
    setup.scenario.key(")");
    let screen = stable(&mut setup.scenario);
    let shown = threads(&setup.scenario);
    assert_eq!(shown.len(), 1);
    assert_eq!(cursor(&setup.scenario), shown[0]);
    assert!(screen.contains("Behind the marker"), "{}", screen.text());
    // `space` on the card hides its line's cards and puts the cursor on the line.
    setup.scenario.key("space");
    stable(&mut setup.scenario);
    assert_eq!(threads(&setup.scenario), []);
    assert_eq!(cursor(&setup.scenario), line);
}

#[test]
fn a_whole_file_comment_stands_behind_its_file_header_marker() {
    let (_fixture, mut setup) = setup_with(ConversationConfig::default(), 120, 40);
    let header = find(&setup.scenario, 0, |item| {
        matches!(item, ReviewItem::FileHeader(_))
    });
    move_to(&mut setup.scenario, header);
    let header = cursor(&setup.scenario);
    setup.scenario.key("c");
    setup.scenario.paste("About the whole file");
    setup.scenario.key("ctrl+s");
    let screen = stable(&mut setup.scenario);
    // Written here, it shows; the header has the marker in the gutter's column.
    assert_eq!(threads(&setup.scenario).len(), 1);
    assert!(screen.contains("About the whole file"), "{}", screen.text());
    let (x, y) = marker(&screen, 1);
    assert!(x > 100, "{x}\n{}", screen.text());
    // `space` on the header hides it; the marker stays on the header.
    let at = index_of(&setup.scenario, &header);
    move_to(&mut setup.scenario, at);
    setup.scenario.key("space");
    let screen = stable(&mut setup.scenario);
    assert_eq!(threads(&setup.scenario), []);
    assert!(
        !screen.contains("About the whole file"),
        "{}",
        screen.text()
    );
    assert_eq!(marker(&screen, 1), (x, y));
    assert_eq!(cursor(&setup.scenario), header);
    // A click on the marker shows it again.
    setup.scenario.click(x, y);
    let screen = stable(&mut setup.scenario);
    assert_eq!(threads(&setup.scenario).len(), 1);
    assert!(screen.contains("About the whole file"), "{}", screen.text());
    // From the top, a thread motion lands on the header while the card is hidden and shows it.
    setup.scenario.key("space");
    stable(&mut setup.scenario);
    assert_eq!(threads(&setup.scenario), []);
    move_to(&mut setup.scenario, 0);
    setup.scenario.key(")");
    stable(&mut setup.scenario);
    let shown = threads(&setup.scenario);
    assert_eq!(shown.len(), 1);
    assert_eq!(cursor(&setup.scenario), shown[0]);
}

#[test]
fn in_side_by_side_each_side_has_its_own_gutter() {
    let (_fixture, mut setup) = setup_with(ConversationConfig::default(), 160, 40);
    comment_on_added_line(&mut setup, "On the new side");
    setup.scenario.key("shift+s");
    let screen = stable(&mut setup.scenario);
    let (x, _) = marker(&screen, 1);
    // An added line's comment is on the new (right) side, at the end of its lane, past the
    // middle of the document.
    let review = setup
        .scenario
        .surface()
        .body_area(crate::surface::REVIEW_PANE_ID)
        .expect("the document");
    assert!(
        x > review.x + review.width / 2,
        "{x} {review:?}\n{}",
        screen.text()
    );
    assert!(review.right() - x <= 8, "{x} {review:?}\n{}", screen.text());
}

#[test]
fn inline_placement_keeps_cards_under_their_line_without_a_gutter() {
    let mut config = ConversationConfig::default();
    config.threads.placement = ThreadPlacement::Inline;
    let (_fixture, mut setup) = setup_with(config, 120, 40);
    let line = comment_on_added_line(&mut setup, "Inline card");
    let screen = stable(&mut setup.scenario);
    assert!(!line_row(&screen).contains('💬'), "{}", screen.text());
    assert!(!setup.scenario.surface().document().unwrap().gutter_mode());
    let at = index_of(&setup.scenario, &line);
    move_to(&mut setup.scenario, at);
    setup.scenario.key("space");
    let screen = stable(&mut setup.scenario);
    assert_eq!(threads(&setup.scenario).len(), 1);
    assert!(
        screen.contains("no folded cards to roll up on this line"),
        "{}",
        screen.text()
    );
}

#[test]
fn too_narrow_for_the_gutter_cards_show_inline_until_it_is_wider() {
    let (_fixture, mut setup) = setup_with(ConversationConfig::default(), 120, 40);
    let line = comment_on_added_line(&mut setup, "Narrow");
    let at = index_of(&setup.scenario, &line);
    move_to(&mut setup.scenario, at);
    setup.scenario.key("space");
    stable(&mut setup.scenario);
    assert_eq!(threads(&setup.scenario), []);
    // Narrower than a diff row's gutter, content cell and lane: the card shows inline.
    setup.scenario.resize(14, 40);
    stable(&mut setup.scenario);
    stable(&mut setup.scenario);
    assert_eq!(threads(&setup.scenario).len(), 1);
    // Wide again, it stands behind its marker again.
    setup.scenario.resize(120, 40);
    let screen = stable(&mut setup.scenario);
    stable(&mut setup.scenario);
    assert_eq!(threads(&setup.scenario), [], "{}", screen.text());
}

#[test]
fn without_the_gutter_folded_cards_on_a_line_roll_up_into_one_row() {
    let mut config = ConversationConfig::default();
    config.threads.placement = ThreadPlacement::Inline;
    let (_fixture, mut setup) = setup_with(config, 120, 40);
    let line = comment_on_added_line(&mut setup, "First note");
    let at = index_of(&setup.scenario, &line);
    move_to(&mut setup.scenario, at);
    setup.scenario.key("a");
    setup.scenario.paste("Is this right?");
    setup.scenario.key("enter");
    let screen = stable(&mut setup.scenario);
    assert_eq!(cards(&setup.scenario).len(), 2, "{}", screen.text());
    // Folded, the two cards on the line roll up into one row saying what they are.
    setup.scenario.key("shift+z");
    let screen = stable(&mut setup.scenario);
    assert_eq!(cards(&setup.scenario).len(), 1, "{}", screen.text());
    let row = screen
        .find("2 folded: 1 thread · 1 AI answer")
        .unwrap_or_else(|| panic!("no rolled-up row:\n{}", screen.text()));
    // `space` on it rolls them out, and again rolls them up, onto the row.
    let head = cards(&setup.scenario)[0].clone();
    assert_eq!(
        cursor(&setup.scenario),
        head,
        "the cursor on a card rolled up moves to the row"
    );
    let at = index_of(&setup.scenario, &head);
    move_to(&mut setup.scenario, at);
    setup.scenario.key("space");
    let screen = stable(&mut setup.scenario);
    assert_eq!(cards(&setup.scenario).len(), 2, "{}", screen.text());
    assert!(!screen.contains("2 folded"), "{}", screen.text());
    let last = cards(&setup.scenario)[1].clone();
    let at = index_of(&setup.scenario, &last);
    move_to(&mut setup.scenario, at);
    setup.scenario.key("space");
    stable(&mut setup.scenario);
    assert_eq!(cards(&setup.scenario), std::slice::from_ref(&head));
    assert_eq!(cursor(&setup.scenario), head);
    // A click on the row rolls them out too.
    setup.scenario.click(row.x, row.y);
    stable(&mut setup.scenario);
    assert_eq!(cards(&setup.scenario).len(), 2);
}
