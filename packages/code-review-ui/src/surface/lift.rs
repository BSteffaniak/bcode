//! The active guide citation raised off the diff (see [`crate::guide::lift`]).
//!
//! The card follows the guide: the current section's active citation (a step, a citation link,
//! a badge or `'` selects it) while the reader is engaged with the guide, or the line a file
//! link of a section or page went to. It shows only while no peek covers the document, and
//! `citation_lift` turns it off or makes it still (as `[tui] reduce_motion` does).

use super::ReviewSurface;
use crate::config::view::CitationLift;
use crate::guide::panel::ActiveLink;
use crate::guide::{LiftMotion, LiftTarget};
use crate::rows::lift::RowLift;
use std::time::Instant;

/// The surface's raised card state.
#[derive(Debug, Default)]
pub(super) struct LiftUi {
    /// The card and its motion.
    pub(super) card: crate::guide::CitationLift,
    /// The file link followed (its path and line), which lifts until a citation is shown.
    pub(super) file: Option<(String, Option<u32>)>,
    /// The link the card belongs to, which the guide panel highlights.
    pub(super) link: Option<ActiveLink>,
    /// The time the current frame paints at, so every row agrees on how far the card is raised.
    pub(super) now: Option<Instant>,
}

impl ReviewSurface {
    /// The card the guide asks for now.
    fn wanted_lift(&self) -> Option<LiftTarget> {
        if self.config.citation_lift == CitationLift::Off || self.guide.peek.is_some() {
            return None;
        }
        if let Some((path, line)) = &self.guide.lift.file {
            return Some(LiftTarget::of_file(path, line.unwrap_or(1).max(1)));
        }
        if !self.guide.state.engaged {
            return None;
        }
        let active = self.guide.state.active.as_ref()?;
        LiftTarget::of_citation(active, active.cite?)
    }

    /// The link the card shown belongs to.
    fn active_link(&self) -> Option<ActiveLink> {
        self.guide.lift.card.shown()?;
        if let Some((path, line)) = &self.guide.lift.file {
            return Some(ActiveLink::File(path.clone(), *line));
        }
        let active = self.guide.state.active.as_ref()?;
        let id = active.current()?.citations.get(active.cite?)?;
        Some(ActiveLink::Citation(id.clone()))
    }

    /// How the card moves, from `citation_lift`, `[tui] reduce_motion`, and whether the review
    /// moves at all (its scroll motion).
    const fn lift_motion(&self) -> LiftMotion {
        if self.config.reduce_motion
            || self.motion.is_zero()
            || matches!(self.config.citation_lift, CitationLift::Still)
        {
            LiftMotion::Still
        } else {
            LiftMotion::Animated
        }
    }

    /// Bring the card in line with the guide at the time this frame paints at. Returns whether
    /// the card's rows changed.
    pub(super) fn sync_citation_lift(&mut self) -> bool {
        let now = Instant::now();
        self.guide.lift.now = Some(now);
        let wanted = self.wanted_lift();
        let motion = self.lift_motion();
        let changed = self.guide.lift.card.sync(wanted.as_ref(), motion, now);
        self.guide.lift.link = self.active_link();
        changed
    }

    /// Lift the line a file link to `path` (at `line`) went to, in place of the active
    /// citation.
    pub(super) fn lift_file_line(&mut self, path: &str, line: Option<u32>) {
        self.guide.lift.file = Some((path.to_owned(), line));
    }

    /// Lift the active citation again (a citation was shown).
    pub(super) fn lift_citation(&mut self) {
        self.guide.lift.file = None;
    }

    /// Use `lift` as `citation_lift` (tests).
    #[cfg(test)]
    pub(crate) const fn set_citation_lift(&mut self, lift: CitationLift) {
        self.config.citation_lift = lift;
    }

    /// Whether the card still moves, so frames keep coming.
    pub(super) fn lift_moving(&self) -> bool {
        self.guide.lift.card.moving(Instant::now())
    }

    /// What rows paint of the card this frame.
    pub(super) fn row_lift(&self) -> Option<RowLift<'_>> {
        self.guide.lift.row_lift()
    }
}

impl LiftUi {
    /// What rows paint of the card this frame.
    pub(super) fn row_lift(&self) -> Option<RowLift<'_>> {
        let target = self.card.shown()?;
        let now = self.now.unwrap_or_else(Instant::now);
        Some(RowLift {
            target,
            raise: self.card.raise(now),
            revision: self.card.revision(),
        })
    }
}
