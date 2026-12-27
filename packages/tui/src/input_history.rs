//! Composer input history state for the TUI.

use std::collections::BTreeSet;

use bcode_session_models::{SessionInputHistoryEntry, SessionInputHistoryPage};

/// Load the next page when fewer older entries than this are left, so that it is usually there
/// before the user gets to it.
pub const PREFETCH_ENTRIES: usize = 20;

/// Result of moving through input history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputHistoryOutcome {
    /// A history entry was selected.
    Entry {
        /// One-based selected entry index.
        index: usize,
        /// Total entry count, unless older entries are still to be loaded.
        total: Option<usize>,
        /// One-based position from the newest entry.
        back: usize,
        /// Selected entry text.
        text: String,
    },
    /// The draft from before history navigation was restored.
    DraftRestored(String),
    /// The entry is on a page that is still to be loaded. Nothing changes until it arrives.
    Loading,
    /// No history entries are available.
    Empty,
    /// Next was requested while not currently browsing history.
    NotBrowsing,
}

/// Input history plus draft restoration state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputHistory {
    entries: Vec<SessionInputHistoryEntry>,
    sequences: BTreeSet<u64>,
    index: Option<usize>,
    browse_len: Option<usize>,
    draft: Option<String>,
    /// Entries before this sequence exist, and are not loaded.
    older_before: Option<u64>,
    page: PageState,
    /// Steps back that wait for a page.
    waiting_steps: usize,
}

/// What became of the request for the page before `older_before`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PageState {
    Unrequested,
    Requested,
    Failed,
}

impl InputHistory {
    /// Create input history from the newest session entries, and the sequence that older ones come
    /// before, if there are any.
    #[must_use]
    pub fn new(entries: &[SessionInputHistoryEntry], older_before: Option<u64>) -> Self {
        let entries = entries
            .iter()
            .filter(|entry| !entry.text.trim().is_empty())
            .cloned()
            .collect::<Vec<_>>();
        Self {
            sequences: entries.iter().map(|entry| entry.sequence).collect(),
            entries,
            index: None,
            browse_len: None,
            draft: None,
            older_before,
            page: PageState::Unrequested,
            waiting_steps: 0,
        }
    }

    /// Whether older entries are still to be loaded.
    #[must_use]
    pub const fn has_older(&self) -> bool {
        self.older_before.is_some()
    }

    /// Whether steps back wait for a page.
    #[must_use]
    pub const fn is_waiting(&self) -> bool {
        self.waiting_steps > 0
    }

    /// The sequence to request a page before, if one is needed now and not requested yet.
    ///
    /// `wanted` tells that something else than navigation needs it.
    pub fn request_page(&mut self, wanted: bool) -> Option<u64> {
        let near_oldest = self.index.is_some_and(|index| index < PREFETCH_ENTRIES);
        if self.page != PageState::Unrequested || !(wanted || near_oldest || self.is_waiting()) {
            return None;
        }
        let before = self.older_before?;
        self.page = PageState::Requested;
        Some(before)
    }

    /// Whether the page before `before` is the one that was requested.
    #[must_use]
    pub fn awaits_page(&self, before: u64) -> bool {
        self.page == PageState::Requested && self.older_before == Some(before)
    }

    /// Add the requested page. Returns how many steps back waited for it, for the caller to take.
    pub fn add_page(&mut self, page: SessionInputHistoryPage) -> usize {
        self.page = PageState::Unrequested;
        // A page that does not get further would be requested forever.
        self.older_before = page
            .older_before
            .filter(|before| self.older_before.is_some_and(|current| *before < current));
        let mut entries = page.entries;
        entries
            .retain(|entry| !entry.text.trim().is_empty() && self.sequences.insert(entry.sequence));
        let added = entries.len();
        self.entries.splice(..0, entries);
        self.index = self.index.map(|index| index + added);
        self.browse_len = self.browse_len.map(|len| len + added);
        std::mem::take(&mut self.waiting_steps)
    }

    /// Give up on the requested page until it is asked for again.
    pub const fn page_failed(&mut self) {
        self.page = PageState::Failed;
        self.waiting_steps = 0;
    }

    /// Allow another request after a failed one.
    pub fn retry_page(&mut self) {
        if self.page == PageState::Failed {
            self.page = PageState::Unrequested;
        }
    }

    /// Return all committed input-history entries.
    #[must_use]
    pub fn entries(&self) -> &[SessionInputHistoryEntry] {
        &self.entries
    }

    /// Push a committed user message without ending active history navigation.
    ///
    /// The transcript also replays messages from before the loaded entries. Those come with their
    /// page.
    pub fn push_committed(&mut self, sequence: u64, timestamp_ms: u64, text: &str) {
        if text.trim().is_empty()
            || self.older_before.is_some_and(|before| sequence < before)
            || !self.sequences.insert(sequence)
        {
            return;
        }
        self.entries.push(SessionInputHistoryEntry {
            sequence,
            timestamp_ms,
            text: text.to_owned(),
        });
    }

    /// Return previous history entry and store draft when starting navigation.
    pub fn previous(&mut self, current_draft: &str) -> InputHistoryOutcome {
        self.retry_page();
        let at_oldest = self.entries.is_empty() || self.index == Some(0);
        if at_oldest && self.has_older() {
            self.waiting_steps = self.waiting_steps.saturating_add(1);
            return InputHistoryOutcome::Loading;
        }
        if self.entries.is_empty() {
            return InputHistoryOutcome::Empty;
        }
        let browse_len = self.browse_len.unwrap_or(self.entries.len());
        let next_index = self.index.map_or_else(
            || browse_len.saturating_sub(1),
            |index| index.saturating_sub(1),
        );
        if self.index.is_none() {
            self.draft = Some(current_draft.to_owned());
            self.browse_len = Some(self.entries.len());
        }
        self.index = Some(next_index);
        self.entry_outcome(next_index)
    }

    /// Return next history entry or the saved draft.
    pub fn next(&mut self) -> InputHistoryOutcome {
        if self.is_waiting() {
            // Take back one of the steps that wait.
            self.waiting_steps -= 1;
            return match self.index {
                _ if self.is_waiting() => InputHistoryOutcome::Loading,
                Some(index) => self.entry_outcome(index),
                None => InputHistoryOutcome::NotBrowsing,
            };
        }
        let Some(index) = self.index else {
            return InputHistoryOutcome::NotBrowsing;
        };
        let browse_len = self.browse_len.unwrap_or(self.entries.len());
        if index + 1 < browse_len {
            let next_index = index + 1;
            self.index = Some(next_index);
            self.entry_outcome(next_index)
        } else {
            self.index = None;
            self.browse_len = None;
            InputHistoryOutcome::DraftRestored(self.draft.take().unwrap_or_default())
        }
    }

    /// Return whether history navigation is active.
    #[must_use]
    pub const fn is_browsing(&self) -> bool {
        self.index.is_some()
    }

    /// Reset active history navigation.
    pub fn reset_navigation(&mut self) {
        self.index = None;
        self.browse_len = None;
        self.draft = None;
        self.waiting_steps = 0;
    }

    fn entry_outcome(&self, index: usize) -> InputHistoryOutcome {
        InputHistoryOutcome::Entry {
            index: index.saturating_add(1),
            total: (!self.has_older()).then_some(self.entries.len()),
            back: self.entries.len().saturating_sub(index),
            text: self.entries[index].text.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{InputHistory, InputHistoryOutcome, PREFETCH_ENTRIES};
    use bcode_session_models::{SessionInputHistoryEntry, SessionInputHistoryPage};

    fn entry(sequence: u64) -> SessionInputHistoryEntry {
        SessionInputHistoryEntry {
            sequence,
            timestamp_ms: sequence,
            text: format!("prompt {sequence}"),
        }
    }

    fn entries(sequences: std::ops::Range<u64>) -> Vec<SessionInputHistoryEntry> {
        sequences.map(entry).collect()
    }

    fn text(outcome: InputHistoryOutcome) -> String {
        match outcome {
            InputHistoryOutcome::Entry { text, .. } | InputHistoryOutcome::DraftRestored(text) => {
                text
            }
            outcome => panic!("no text: {outcome:?}"),
        }
    }

    #[test]
    fn a_page_is_requested_once_before_the_user_gets_to_it_and_joins_in_front() {
        let mut history = InputHistory::new(&entries(100..200), Some(100));
        assert_eq!(history.request_page(false), None);
        for sequence in (100..200).rev() {
            assert_eq!(
                text(history.previous("draft")),
                format!("prompt {sequence}")
            );
            let near = sequence < 100 + PREFETCH_ENTRIES as u64;
            assert!(!history.is_waiting());
            if near && !history.awaits_page(100) {
                assert_eq!(history.request_page(false), Some(100));
            }
            assert_eq!(history.request_page(false), None);
        }
        assert!(history.awaits_page(100));
        let page = SessionInputHistoryPage {
            entries: entries(50..100),
            older_before: None,
        };
        assert_eq!(history.add_page(page), 0);
        assert_eq!(text(history.previous("draft")), "prompt 99");
        assert_eq!(text(history.next()), "prompt 100");
        assert_eq!(history.request_page(true), None);
        for _ in 101..200 {
            history.next();
        }
        assert_eq!(text(history.next()), "draft");
        assert_eq!(history.entries(), entries(50..200));
    }

    #[test]
    fn replayed_messages_from_before_the_loaded_entries_wait_for_their_page() {
        let mut history = InputHistory::new(&entries(5..7), Some(5));
        for sequence in [2, 5, 9] {
            history.push_committed(sequence, sequence, &format!("prompt {sequence}"));
        }
        assert_eq!(history.request_page(true), Some(5));
        let page = SessionInputHistoryPage {
            entries: entries(1..5),
            older_before: None,
        };
        history.add_page(page);
        assert_eq!(history.entries(), [entries(1..7), entries(9..10)].concat());
    }

    #[test]
    fn a_page_that_gets_no_further_ends_the_history() {
        let mut history = InputHistory::new(&entries(5..7), Some(5));
        assert_eq!(history.request_page(true), Some(5));
        let page = SessionInputHistoryPage {
            entries: Vec::new(),
            older_before: Some(5),
        };
        history.add_page(page);
        assert!(!history.has_older());
    }
}
