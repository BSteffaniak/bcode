//! The active citation lifted off the diff.
//!
//! When the reader steps to a citation (stepping through the guide, a citation or file link in
//! a section or page, a gutter badge, `'` on a cited line), its lines rise out of the diff as a
//! raised card: a frame whose top edge carries the citation's number and its section's title,
//! a drop shadow, a brighter surface, and the code around it faded back. Only the active
//! citation lifts; other citations of the same lines keep their badges.
//!
//! [`LiftTarget`] says which lines lift and how the card is titled; [`CitationLift`] is the card
//! on screen and its motion: a short rise when a citation becomes active and a settle when it
//! stops being so (immediate under `citation_lift = "still"` or `[tui] reduce_motion`). The card's
//! rows stay in the document while it settles, so layout changes only when a card appears or is
//! gone.

use super::marks::GuideMarks;
use super::state::ActiveGuide;
use bcode_code_review::document::FileKey;
use bcode_code_review_models::ReviewLineSide;
use bmux_tui::style::Easing;
use bmux_tui::transition::Transition;
use std::time::{Duration, Instant};

/// How long a card takes to rise or settle.
pub const LIFT_DURATION: Duration = Duration::from_millis(150);

/// The lines a raised card lifts and its title.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiftTarget {
    /// The cited source's selector; `None` matches the path in any source.
    pub source: Option<String>,
    /// The cited file.
    pub path: String,
    /// The cited side.
    pub side: ReviewLineSide,
    /// First cited line.
    pub start: u32,
    /// Last cited line.
    pub end: u32,
    /// The citation's number, for the tab.
    pub number: Option<u16>,
    /// The tab's label: the citing section's title, or where a file link points.
    pub label: String,
}

impl LiftTarget {
    /// The card of the current section's citation at `cite`, when the guide has one there with
    /// cited lines in the review.
    #[must_use]
    pub fn of_citation(active: &ActiveGuide, cite: usize) -> Option<Self> {
        let entry = active.current()?;
        let id = entry.citations.get(cite)?;
        let target = active.target(id)?;
        if target.relation == bcode_code_review_models::CitationRelation::OutsideReview {
            return None;
        }
        Some(Self {
            source: target.source_id,
            path: target.path,
            side: target.side,
            start: target.lines.start,
            end: target.lines.end.max(target.lines.start),
            number: active.number(id),
            label: entry.title.clone(),
        })
    }

    /// The card of a file link to `line` of `path` (on its new side).
    #[must_use]
    pub fn of_file(path: &str, line: u32) -> Self {
        Self {
            source: None,
            path: path.to_owned(),
            side: ReviewLineSide::New,
            start: line,
            end: line,
            number: None,
            label: format!("{path}:{line}"),
        }
    }

    /// Whether this card lifts `line` on `side` of `file`, whose source `marks` binds.
    #[must_use]
    pub fn lifts(
        &self,
        marks: &GuideMarks,
        file: &FileKey,
        side: ReviewLineSide,
        line: u32,
    ) -> bool {
        side == self.side
            && (self.start..=self.end).contains(&line)
            && file.path == self.path
            && self
                .source
                .as_deref()
                .is_none_or(|source| source == marks.selector(file))
    }

    /// Whether this card can lift anything in `file`.
    #[must_use]
    pub fn in_file(&self, marks: &GuideMarks, file: &FileKey) -> bool {
        file.path == self.path
            && self
                .source
                .as_deref()
                .is_none_or(|source| source == marks.selector(file))
    }
}

/// How the card moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LiftMotion {
    /// A short rise and settle.
    #[default]
    Animated,
    /// Shown and gone at once.
    Still,
}

/// The raised card on screen and its motion.
#[derive(Debug, Clone, Default)]
pub struct CitationLift {
    /// The card in the document: rising, raised, or settling.
    shown: Option<LiftTarget>,
    /// How far it is raised (0 flat, 1 raised).
    raise: Transition,
    /// Changes whenever the card's rows change (a card appears, changes, or is gone).
    revision: u64,
    /// How far the card was raised when last brought in line, so motion continues until a
    /// frame shows it settled.
    synced: f64,
}

impl CitationLift {
    /// Show `wanted` (or no card) at `now`. A new card replaces the one shown and rises from
    /// flat; no card settles the one shown, which leaves once flat. Returns whether the card's
    /// rows changed.
    pub fn sync(&mut self, wanted: Option<&LiftTarget>, motion: LiftMotion, now: Instant) -> bool {
        let duration = match motion {
            LiftMotion::Animated => LIFT_DURATION,
            LiftMotion::Still => Duration::ZERO,
        };
        let changed = self.bring(wanted, duration, now);
        self.synced = self.raise(now);
        changed
    }

    fn bring(&mut self, wanted: Option<&LiftTarget>, duration: Duration, now: Instant) -> bool {
        match (wanted, self.shown.as_ref()) {
            (Some(wanted), Some(shown)) if wanted == shown => {
                if self.raise.target() < 1.0 {
                    self.raise.retarget(now, 1.0, duration, Easing::EaseOut);
                }
                false
            }
            (Some(wanted), _) => {
                self.shown = Some(wanted.clone());
                self.raise = Transition::at(0.0);
                self.raise.retarget(now, 1.0, duration, Easing::EaseOut);
                self.revision = self.revision.wrapping_add(1);
                true
            }
            (None, Some(_)) => {
                if self.raise.target() > 0.0 {
                    self.raise.retarget(now, 0.0, duration, Easing::EaseIn);
                }
                if self.raise.rests_at(now, 0.0) {
                    self.shown = None;
                    self.revision = self.revision.wrapping_add(1);
                    return true;
                }
                false
            }
            (None, None) => false,
        }
    }

    /// The card in the document, while it is.
    #[must_use]
    pub const fn shown(&self) -> Option<&LiftTarget> {
        self.shown.as_ref()
    }

    /// How far the card is raised at `now` (0 flat, 1 raised).
    #[must_use]
    pub fn raise(&self, now: Instant) -> f64 {
        if self.shown.is_none() {
            return 0.0;
        }
        self.raise.value(now)
    }

    /// Whether the card still moves after `now`: its motion runs, the last frame did not show
    /// it settled yet, or it waits to leave once flat.
    #[must_use]
    pub fn moving(&self, now: Instant) -> bool {
        self.shown.is_some()
            && (self.raise.is_running(now)
                || (self.synced - self.raise.target()).abs() > f64::EPSILON
                || self.raise.target() <= 0.0)
    }

    /// Identifies the card's rows.
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(start: u32) -> LiftTarget {
        LiftTarget {
            source: Some("s".to_owned()),
            path: "a.rs".to_owned(),
            side: ReviewLineSide::New,
            start,
            end: start + 3,
            number: Some(2),
            label: "Retry policy".to_owned(),
        }
    }

    #[test]
    fn a_card_rises_settles_and_leaves_once_flat() {
        let start = Instant::now();
        let mut lift = CitationLift::default();
        assert!(lift.sync(Some(&target(10)), LiftMotion::Animated, start));
        assert!(lift.raise(start) < 0.01);
        assert!(lift.moving(start));
        let mid = lift.raise(start + LIFT_DURATION / 2);
        assert!(mid > 0.3 && mid < 1.0, "{mid}");
        let up = start + LIFT_DURATION;
        assert!((lift.raise(up) - 1.0).abs() < 1e-9);
        // Motion goes on until a frame showed the card settled.
        assert!(lift.moving(up));
        assert!(!lift.sync(Some(&target(10)), LiftMotion::Animated, up));
        assert!(!lift.moving(up));
        // The same target again changes nothing.
        assert!(!lift.sync(Some(&target(10)), LiftMotion::Animated, up));
        // No target settles it; its rows stay until it is flat.
        assert!(!lift.sync(None, LiftMotion::Animated, up));
        assert!(lift.shown().is_some());
        assert!(lift.moving(up + LIFT_DURATION / 2));
        assert!(lift.sync(None, LiftMotion::Animated, up + LIFT_DURATION));
        assert!(lift.shown().is_none());
        assert!(!lift.moving(up + LIFT_DURATION));
    }

    #[test]
    fn a_new_target_replaces_the_card_and_rises_from_flat() {
        let start = Instant::now();
        let mut lift = CitationLift::default();
        lift.sync(Some(&target(10)), LiftMotion::Animated, start);
        let revision = lift.revision();
        let later = start + LIFT_DURATION * 2;
        assert!(lift.sync(Some(&target(40)), LiftMotion::Animated, later));
        assert_ne!(lift.revision(), revision);
        assert_eq!(lift.shown().map(|shown| shown.start), Some(40));
        assert!(lift.raise(later) < 0.01);
        // Coming back while settling rises again from where it is.
        lift.sync(None, LiftMotion::Animated, later + LIFT_DURATION);
        let settling = later + LIFT_DURATION + LIFT_DURATION / 2;
        lift.sync(None, LiftMotion::Animated, settling);
        let low = lift.raise(settling);
        assert!(!lift.sync(Some(&target(40)), LiftMotion::Animated, settling));
        assert!((lift.raise(settling) - low).abs() < 1e-9);
        assert!(lift.raise(settling + LIFT_DURATION) > 0.99);
    }

    #[test]
    fn still_motion_shows_and_removes_cards_at_once() {
        let start = Instant::now();
        let mut lift = CitationLift::default();
        lift.sync(Some(&target(10)), LiftMotion::Still, start);
        assert!((lift.raise(start) - 1.0).abs() < 1e-9);
        assert!(!lift.moving(start));
        assert!(lift.sync(None, LiftMotion::Still, start));
        assert!(lift.shown().is_none());
    }
}
