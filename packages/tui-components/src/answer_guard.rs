//! When a question on the screen may be answered.
//!
//! A question opens on its own, so a key or a click may already be on its way to something else.
//! It answers only what the user could read: the question has to be on the screen, and left alone
//! there for [`READ_TIME`]. Input that comes earlier starts the time over, so a line being typed
//! does not run into the end of it.
//!
//! Every time is an argument, so tests simulate it.

use web_time::{Duration, Instant};

/// How long a question has to be on the screen, without input, before it can be answered.
pub const READ_TIME: Duration = Duration::from_millis(500);

/// Whether one way to answer a question is open yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AnswerGuard {
    /// It was not on the screen yet.
    #[default]
    Unseen,
    /// It is on the screen, without input since then.
    Seen(Instant),
    /// It can be answered.
    Open,
}

impl AnswerGuard {
    /// A frame is on the screen since `now`, with the question or without.
    ///
    /// Once read, a question stays answerable when it scrolls away.
    pub const fn presented(&mut self, visible: bool, now: Instant) {
        match (*self, visible) {
            (Self::Unseen, true) => *self = Self::Seen(now),
            (Self::Seen(_), false) => *self = Self::Unseen,
            _ => {}
        }
    }

    /// The user pressed something at `now`, whatever it was meant for.
    pub fn input(&mut self, now: Instant) {
        if !self.elapse(now) && matches!(self, Self::Seen(_)) {
            *self = Self::Seen(now);
        }
    }

    /// Open once the time has passed. Returns whether that was now.
    pub fn elapse(&mut self, now: Instant) -> bool {
        let elapsed = self.due().is_some_and(|due| due <= now);
        if elapsed {
            *self = Self::Open;
        }
        elapsed
    }

    /// When the question can be answered if nothing is pressed until then.
    #[must_use]
    pub fn due(self) -> Option<Instant> {
        match self {
            Self::Seen(since) => Some(since + READ_TIME),
            Self::Unseen | Self::Open => None,
        }
    }

    /// Whether the question can be answered.
    #[must_use]
    pub const fn is_open(self) -> bool {
        matches!(self, Self::Open)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_question_opens_after_it_was_seen_and_left_alone() {
        let start = Instant::now();
        let mut guard = AnswerGuard::default();
        guard.input(start + READ_TIME * 9);
        assert!(!guard.is_open(), "never painted");

        guard.presented(true, start);
        guard.input(start + READ_TIME / 2);
        guard.presented(true, start + READ_TIME / 2);
        guard.input(start + READ_TIME);
        assert!(!guard.is_open(), "each early key starts the time over");
        assert_eq!(guard.due(), Some(start + READ_TIME * 2));
        guard.input(start + READ_TIME * 2);
        assert!(guard.is_open());
        guard.presented(false, start + READ_TIME * 3);
        assert!(guard.is_open(), "scrolling away does not unread it");
    }

    #[test]
    fn a_question_that_leaves_the_screen_too_early_is_unread() {
        let start = Instant::now();
        let mut guard = AnswerGuard::default();
        guard.presented(true, start);
        guard.presented(false, start + READ_TIME / 2);
        guard.input(start + READ_TIME * 2);
        assert!(!guard.is_open());
    }
}
