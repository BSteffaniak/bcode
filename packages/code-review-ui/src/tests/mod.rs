//! Review screen tests, driven through the scenario harness against the real data layer
//! (in-process) over generated fixture repositories.

mod app;
mod appearance;
mod assistant;
mod assistant_actions;
mod assistant_context;
mod assistant_dock;
mod assistant_in_review;
mod assistant_models;
mod assistant_threads;
mod benchmark;
mod chrome;
mod citation_lift;
mod comment_gutter;
mod compare;
mod conversation;
mod feed;
mod files;
mod guide;
mod guide_assistant;
mod guide_fanout;
mod guide_html;
mod guide_lifecycle;
mod guide_pages;
mod guide_review;
mod guide_share;
mod interaction;
mod panel_controls;
mod parity;
mod permission_bypass;
mod publish;
mod screen;
mod series_pr_parity;
mod series_product;
mod series_streaming;
mod series_views;
mod thread_questions;
mod uncommitted;
mod wizard;

use super::ReviewSurface;
use super::config::ReviewViewConfig;
use crate::testing::backend::TestBackend;
use crate::testing::fixture::GitFixture;
use crate::testing::harness::{Scenario, Screen};
use bcode_code_review_models::{ReviewTarget, ReviewWorkspace};

/// A surface reviewing `target` in `fixture`.
fn surface(fixture: &GitFixture, target: ReviewTarget, config: ReviewViewConfig) -> ReviewSurface {
    let workspace = ReviewWorkspace::from_target(fixture.root().to_path_buf(), target);
    ReviewSurface::new(
        TestBackend::default().services(),
        fixture.root().to_path_buf(),
        workspace.sources,
        workspace.title,
        config,
    )
    .with_scroll_motion(std::time::Duration::ZERO)
}

/// Render and settle until the surface issues no more work and the screen stops changing.
/// Thread settings that keep every card under its line, for tests about the cards themselves
/// rather than the comment gutter.
fn inline_cards() -> crate::config::conversation::ConversationConfig {
    let mut config = crate::config::conversation::ConversationConfig::default();
    config.threads.placement = crate::config::conversation::ThreadPlacement::Inline;
    config
}

fn stable(scenario: &mut Scenario<ReviewSurface>) -> Screen {
    let mut previous = scenario.frame();
    for _ in 0..64 {
        let screen = scenario.frame();
        if screen.text() == previous.text()
            && scenario.surface().outstanding_requests() == 0
            && scenario.host().pending_tasks() == 0
        {
            return screen;
        }
        previous = screen;
    }
    panic!("screen did not stabilize:\n{}", previous.text());
}

/// Open `target` at `width` x `height` and wait until the first screen is stable.
fn open(
    fixture: &GitFixture,
    target: ReviewTarget,
    width: u16,
    height: u16,
) -> (Scenario<ReviewSurface>, Screen) {
    let mut scenario = Scenario::new(
        surface(fixture, target, ReviewViewConfig::default()),
        width,
        height,
    );
    let screen = stable(&mut scenario);
    (scenario, screen)
}

/// Cursor stops from item `from` to item `to` (the count a `j`/`k` motion needs): a file's
/// details and the break after it are not stops.
fn stops_between(
    doc: &bcode_code_review::document::ReviewDocument,
    from: usize,
    to: usize,
) -> usize {
    use bcode_code_review::document::ReviewItem;
    let (low, high) = (from.min(to), from.max(to));
    (low + 1..=high)
        .filter(|index| {
            !matches!(
                doc.item(*index),
                Some(ReviewItem::FileDetails(_) | ReviewItem::FileEnd(_))
            )
        })
        .count()
}
