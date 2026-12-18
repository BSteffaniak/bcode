//! Cards' viewed and folded states (see `docs/review-thread-cards.md`): comment threads, and
//! AI answers (keyed [`AI_PREFIX`] and the exchange id, Bcode's answer being the comment from
//! someone else, so a new answer makes a viewed card unviewed again).
//!
//! * Viewed marks live in the workspace (`viewed_threads`), saved with viewed files.
//! * Folds by hand live in the presentation state (`thread_folds`).
//! * What shows folded is computed from both, the thread's resolution, and the configuration,
//!   whenever any of them changes ([`ReviewSurface::refresh_threads`]).
//! * With the comment gutter (`conversation.threads.placement = "gutter"`, the default), cards
//!   anchored at a line (or, with no line to sit on, at their file's header) stand behind the
//!   line's marker unless shown (`shown_threads`, saved
//!   with the presentation state): the marker or `space` shows or hides a line's cards, a jump
//!   or motion to a card shows it, and a new card or a new comment from someone else shows its
//!   card by itself ([`ReviewSurface::sync_gutter`]).

use super::ReviewSurface;
use super::annotate::now_ms;
use crate::rows::ThreadLook;
use crate::rows::thread_card::{AI_PREFIX, ai_key};
use bcode_code_review::document::{GutterEntry, GutterEntryKind, ItemKey, NavKind};
use bcode_code_review::threads::{self, CommentRef, ThreadViewed};
use bcode_code_review_models::{ThreadFoldMark, ThreadViewMark};
use bmux_tui_components::status_bar::StatusSeverity;
use std::collections::{BTreeMap, BTreeSet};

impl ReviewSurface {
    /// Every card shown: threads, and AI answers with an exchange.
    pub(super) fn card_ids(&self) -> BTreeSet<String> {
        let mut ids = self.notes.thread_ids();
        ids.extend(
            self.notes
                .exchanges()
                .iter()
                .map(|exchange| ai_key(&exchange.exchange_id)),
        );
        ids
    }

    /// A card's comments as viewed state counts them (id, whether you wrote it). An AI answer
    /// has one, its latest update, from Bcode.
    fn card_comments(&self, key: &str) -> Vec<(String, bool)> {
        key.strip_prefix(AI_PREFIX).map_or_else(
            || self.notes.comment_refs(key),
            |exchange_id| {
                self.notes
                    .exchange(exchange_id)
                    .map(|exchange| {
                        vec![(format!("{exchange_id}@{}", exchange.updated_at_ms), false)]
                    })
                    .unwrap_or_default()
            },
        )
    }

    /// The card at the cursor: its thread, or its AI answer.
    pub(super) fn card_key_at_cursor(&self) -> Option<String> {
        let review = self.review.as_ref()?;
        match review.doc.item(review.cursor_index)? {
            bcode_code_review::document::ReviewItem::Thread(thread) => {
                Some(thread.thread_id.clone())
            }
            bcode_code_review::document::ReviewItem::AgentThread(agent) => Some(ai_key(&agent.id)),
            _ => None,
        }
    }

    /// The document key of card `id` (a thread id, or [`AI_PREFIX`] and an AI answer's id).
    fn card_item_key(id: &str) -> ItemKey {
        id.strip_prefix(AI_PREFIX).map_or_else(
            || ItemKey::Thread {
                thread_id: id.to_owned(),
            },
            |answer| ItemKey::AgentThread {
                id: answer.to_owned(),
            },
        )
    }

    /// The card id of a thread or AI answer item key.
    fn item_card_id(key: &ItemKey) -> Option<String> {
        match key {
            ItemKey::Thread { thread_id } => Some(thread_id.clone()),
            ItemKey::AgentThread { id } => Some(ai_key(id)),
            _ => None,
        }
    }

    /// The viewed mark of `thread_id`.
    fn thread_mark(&self, thread_id: &str) -> Option<&ThreadViewMark> {
        self.workspace
            .as_ref()?
            .viewed_threads
            .iter()
            .find(|mark| mark.thread_id == thread_id)
    }

    /// Recompute every thread's viewed state, and which show folded. Bumps the folds' revision
    /// when anything changed.
    pub(super) fn refresh_threads(&mut self) {
        let rules = self.services.conversation_config().fold_rules();
        let mut looks = BTreeMap::new();
        let mut collapsed = BTreeSet::new();
        let mut others = BTreeMap::new();
        let mut fresh = BTreeSet::new();
        let mut remote = BTreeSet::new();
        for thread_id in self.card_ids() {
            let refs = self.card_comments(&thread_id);
            others.insert(
                thread_id.clone(),
                refs.iter().filter(|(_, mine)| !mine).count(),
            );
            let comments: Vec<CommentRef> = refs
                .iter()
                .map(|(id, mine)| CommentRef { id, mine: *mine })
                .collect();
            let mark = self.thread_mark(&thread_id);
            let viewed = threads::viewed(mark, &comments);
            let forge = self.notes.remote(&thread_id);
            if matches!(viewed, ThreadViewed::Stale { .. }) || forge.is_some_and(|info| info.new) {
                fresh.insert(thread_id.clone());
            }
            if forge.is_some() {
                remote.insert(thread_id.clone());
            }
            let new = comments
                .iter()
                .filter(|comment| threads::is_new(mark, **comment))
                .map(|comment| comment.id.to_owned())
                .collect();
            let resolved =
                !thread_id.starts_with(AI_PREFIX) && self.notes.thread_resolved(&thread_id);
            let hand = self.folds.hand.get(&thread_id).cloned();
            if threads::folded(hand, viewed, resolved, comments.len(), rules) {
                collapsed.insert(thread_id.clone());
            }
            looks.insert(thread_id, ThreadLook { viewed, new });
        }
        let arrived = self.note_arrivals(others, &fresh, &remote);
        if collapsed != self.folds.collapsed || looks != self.folds.threads || arrived {
            self.folds.collapsed = collapsed;
            self.folds.threads = looks;
            self.folds_changed();
        }
        if arrived {
            self.persist_presentation(true);
        }
        self.sync_gutter();
    }

    /// Show the cards that arrived since the last refresh (`remote`, pull request threads, only
    /// when `fresh`), and those with a comment from someone else since then; forget cards that
    /// are gone. The first refresh after the review's comments load shows the `fresh` ones:
    /// comments new since you viewed them, or a pull request thread new since you last looked.
    /// Returns whether any card was shown.
    fn note_arrivals(
        &mut self,
        others: BTreeMap<String, usize>,
        fresh: &BTreeSet<String>,
        remote: &BTreeSet<String>,
    ) -> bool {
        let Some(known) = self.folds.known.as_mut() else {
            self.folds.known = Some(others);
            let mut shown = false;
            for id in fresh {
                shown |= self.folds.shown.insert(id.clone());
            }
            return shown;
        };
        let mut shown = false;
        // Cards seen and gone since (such as a draft saved under its stored id) are no longer
        // shown; cards not seen yet (still loading) keep their saved state.
        let gone: Vec<String> = known
            .keys()
            .filter(|id| !others.contains_key(*id))
            .cloned()
            .collect();
        for id in gone {
            known.remove(&id);
            shown |= self.folds.shown.remove(&id);
        }
        for (id, count) in others {
            let before = known.insert(id.clone(), count);
            // A pull request thread streams in after the review opens: it shows when the forge
            // says it is new, or when someone else adds to it, never merely by appearing.
            let arrived = match before {
                Some(before) => count > before,
                None if remote.contains(&id) => fresh.contains(&id),
                None => true,
            };
            if arrived {
                shown |= self.folds.shown.insert(id);
            }
        }
        shown
    }

    /// Put the document in gutter mode with the cards to show under their lines, or show every
    /// card inline (configured so, or while the diff is too narrow for the gutter). Cards a jump
    /// showed are kept shown.
    pub(super) fn sync_gutter(&mut self) {
        let revealed: Vec<ItemKey> = self
            .review
            .as_mut()
            .map(|review| std::mem::take(&mut review.revealed))
            .unwrap_or_default();
        let mut persist = false;
        for key in &revealed {
            if let Some(id) = Self::item_card_id(key) {
                persist |= self.folds.shown.insert(id.clone());
                self.folds.unrolled.insert(id);
            }
        }
        if persist {
            self.folds_changed();
            self.persist_presentation(true);
        }
        let threads = &self.services.conversation_config().threads;
        let gutter = (threads.placement == crate::config::conversation::ThreadPlacement::Gutter
            && !self.gutter_blocked())
        .then(|| {
            let mut shown: BTreeSet<ItemKey> = self
                .folds
                .shown
                .iter()
                .map(|id| Self::card_item_key(id))
                .collect();
            if threads.inline_unviewed {
                shown.extend(
                    self.folds
                        .threads
                        .iter()
                        .filter(|(_, look)| look.viewed != ThreadViewed::Viewed)
                        .map(|(id, _)| Self::card_item_key(id)),
                );
            }
            shown
        });
        let rolled = if gutter.is_none() && threads.roll_up {
            self.rolled_cards()
        } else {
            BTreeMap::new()
        };
        if let Some(review) = self.review.as_mut() {
            let was = review.doc.gutter_mode();
            // A card at the cursor rolling up leaves the cursor on the row it rolls up into.
            let head = review
                .doc
                .item(review.cursor_index)
                .and_then(|item| rolled.get(&item.key()))
                .cloned();
            review.doc.set_gutter(gutter, true);
            review.doc.set_rolled(rolled.into_keys().collect());
            review.note_splices();
            if let Some(index) = head.and_then(|key| review.doc.index_of(&key)) {
                review.set_cursor(
                    index,
                    bmux_tui_components::virtual_list::AnchorPolicy::Center,
                );
            }
            if review.doc.gutter_mode() != was {
                // Every diff row gains or loses the gutter's lane: lay them all out again.
                self.layout_revision += 1;
            }
        }
    }

    /// Whether the card of `entry` shows folded.
    fn entry_folded(&self, entry: &GutterEntry) -> bool {
        Self::item_card_id(&entry.key).is_some_and(|id| self.folds.collapsed.contains(&id))
    }

    /// The runs of two or more consecutive folded cards among a line's `entries`.
    fn folded_runs<'e>(&self, entries: &'e [GutterEntry]) -> Vec<&'e [GutterEntry]> {
        entries
            .chunk_by(|a, b| self.entry_folded(a) == self.entry_folded(b))
            .filter(|run| run.len() > 1 && self.entry_folded(&run[0]))
            .collect()
    }

    /// Whether a run of folded cards was rolled out (one of them is, by hand or by a jump).
    fn unrolled(&self, run: &[GutterEntry]) -> bool {
        run.iter().any(|entry| {
            Self::item_card_id(&entry.key).is_some_and(|id| self.folds.unrolled.contains(&id))
        })
    }

    /// The cards rolled up behind the first of their run of folded cards on a line, each with
    /// that first card.
    fn rolled_cards(&self) -> BTreeMap<ItemKey, ItemKey> {
        let Some(review) = self.review.as_ref() else {
            return BTreeMap::new();
        };
        review
            .doc
            .card_lines()
            .flat_map(|(_, entries)| self.folded_runs(entries))
            .filter(|run| !self.unrolled(run))
            .flat_map(|run| {
                run[1..]
                    .iter()
                    .map(|entry| (entry.key.clone(), run[0].key.clone()))
            })
            .collect()
    }

    /// Roll a line's folded cards (its `entries`) out when some are rolled up, else roll them
    /// up again (see [`Self::sync_gutter`] for the cursor). Returns whether the line
    /// had a run of folded cards.
    fn toggle_roll(&mut self, entries: &[GutterEntry]) -> bool {
        let runs: Vec<Vec<GutterEntry>> = self
            .folded_runs(entries)
            .into_iter()
            .map(<[GutterEntry]>::to_vec)
            .collect();
        if runs.is_empty() {
            return false;
        }
        let roll_out = runs.iter().any(|run| !self.unrolled(run));
        for run in &runs {
            for id in run
                .iter()
                .filter_map(|entry| Self::item_card_id(&entry.key))
            {
                if roll_out {
                    self.folds.unrolled.insert(id);
                } else {
                    self.folds.unrolled.remove(&id);
                }
            }
        }
        self.folds_changed();
        self.sync_gutter();
        true
    }

    /// Show cards inline while the document is too narrow for the comment gutter (a diff row
    /// was laid out without its lane), and behind the gutter again once it is wider than that.
    /// Returns whether the document changed.
    pub(super) fn check_gutter_room(&mut self) -> bool {
        let Some((width, missing)) = self
            .review
            .as_mut()
            .and_then(|review| review.lane_room.take())
        else {
            return false;
        };
        let blocked = match self.folds.gutter_blocked_at {
            Some(at) if width > at => None,
            None if missing => Some(width),
            unchanged => unchanged,
        };
        if blocked == self.folds.gutter_blocked_at {
            return false;
        }
        self.folds.gutter_blocked_at = blocked;
        self.sync_gutter();
        true
    }

    /// Whether the diff was too narrow for the comment gutter.
    const fn gutter_blocked(&self) -> bool {
        self.folds.gutter_blocked_at.is_some()
    }

    /// `space`: show or hide the cursor line's cards ([`Self::toggle_line_cards`]), or say why
    /// there is nothing to do.
    pub(super) fn line_cards_action(&mut self) {
        if self.toggle_line_cards() {
            return;
        }
        let gutter = self
            .review
            .as_ref()
            .is_some_and(|review| review.doc.gutter_mode());
        self.set_status(
            if gutter {
                "no comments or AI answers on this line"
            } else {
                "no folded cards to roll up on this line"
            },
            StatusSeverity::Info,
        );
    }

    /// Show the cards of the line at the cursor (or of the card's line, at a card) when any
    /// stands behind its marker, else hide them all; without the gutter, roll its folded cards
    /// out or up. Returns whether the line had any to show or hide.
    pub(super) fn toggle_line_cards(&mut self) -> bool {
        let Some(review) = self.review.as_ref() else {
            return false;
        };
        let at = review.cursor_index;
        let line = match review
            .doc
            .item(at)
            .map(bcode_code_review::document::ReviewItem::key)
        {
            Some(key @ (ItemKey::Thread { .. } | ItemKey::AgentThread { .. })) => {
                review.doc.gutter_line_of(&key).map(|(index, _)| index)
            }
            _ => Some(at),
        };
        let Some(line) = line else {
            return false;
        };
        let entries = review.doc.gutter_entries(line).to_vec();
        if entries.is_empty() {
            return false;
        }
        if !review.doc.gutter_mode() {
            return self.toggle_roll(&entries);
        }
        self.toggle_entries(line, &entries);
        true
    }

    /// Show the cards of the line at `line` when any is hidden, else hide them all; the cursor
    /// stays on the line when its cards hide.
    pub(super) fn toggle_entries(
        &mut self,
        line: usize,
        entries: &[bcode_code_review::document::GutterEntry],
    ) {
        let show = entries.iter().any(|entry| !entry.shown);
        for entry in entries {
            if let Some(id) = Self::item_card_id(&entry.key) {
                if show {
                    self.folds.shown.insert(id);
                } else {
                    self.folds.shown.remove(&id);
                }
            }
        }
        let line_key = self
            .review
            .as_ref()
            .and_then(|review| review.doc.item(line))
            .map(bcode_code_review::document::ReviewItem::key);
        self.folds_changed();
        self.persist_presentation(true);
        self.sync_gutter();
        if !show
            && let Some(review) = self.review.as_mut()
            && let Some(index) = line_key.and_then(|key| review.doc.index_of(&key))
        {
            review.set_cursor(
                index,
                bmux_tui_components::virtual_list::AnchorPolicy::Center,
            );
        }
    }

    /// After a thread motion of `kind` lands on a line standing in for cards behind its marker,
    /// show those cards and move to the first.
    pub(super) fn open_cards_at_cursor(&mut self, kind: NavKind) {
        let Some(review) = self.review.as_ref() else {
            return;
        };
        let wanted = |entry: &bcode_code_review::document::GutterEntry| {
            !entry.shown
                && match kind {
                    NavKind::OpenThread => {
                        matches!(entry.kind, GutterEntryKind::Thread { resolved: false })
                    }
                    NavKind::AiAnswer => entry.kind == GutterEntryKind::Agent,
                    _ => true,
                }
        };
        let cards: Vec<ItemKey> = review
            .doc
            .gutter_entries(review.cursor_index)
            .iter()
            .filter(|entry| wanted(entry))
            .map(|entry| entry.key.clone())
            .collect();
        let Some(first) = cards.first().cloned() else {
            return;
        };
        for key in &cards {
            if let Some(id) = Self::item_card_id(key) {
                self.folds.shown.insert(id);
            }
        }
        self.folds_changed();
        self.persist_presentation(true);
        self.sync_gutter();
        if let Some(review) = self.review.as_mut()
            && let Some(index) = review.doc.index_of(&first)
        {
            review.set_cursor(
                index,
                bmux_tui_components::virtual_list::AnchorPolicy::Center,
            );
        }
    }

    /// Whether `thread_id` shows as viewed.
    pub(super) fn thread_viewed(&self, thread_id: &str) -> ThreadViewed {
        self.folds
            .threads
            .get(thread_id)
            .map_or(ThreadViewed::Unviewed, |look| look.viewed)
    }

    /// Mark `thread_id` viewed (pinned to its comments now) or unviewed. Its fold goes back to
    /// following the mark.
    pub(super) fn set_thread_viewed(&mut self, thread_id: &str, viewed: bool) {
        let refs = self.card_comments(thread_id);
        let comments: Vec<CommentRef> = refs
            .iter()
            .map(|(id, mine)| CommentRef { id, mine: *mine })
            .collect();
        let mark = threads::mark(thread_id, &comments, now_ms());
        let workspace = self.workspace_mut();
        workspace
            .viewed_threads
            .retain(|mark| mark.thread_id != thread_id);
        if viewed {
            workspace.viewed_threads.push(mark);
        }
        self.folds.hand.remove(thread_id);
        self.request_save();
        self.persist_presentation(true);
        self.refresh_threads();
    }

    /// Toggle the cursor card's viewed mark (`v` on a thread or an AI answer). Returns whether
    /// the cursor is on one.
    pub(super) fn toggle_thread_viewed(&mut self) -> bool {
        let Some(key) = self.card_key_at_cursor() else {
            return false;
        };
        if key.starts_with(AI_PREFIX) && self.card_comments(&key).is_empty() {
            self.set_status("this answer has no question to view", StatusSeverity::Info);
            return true;
        }
        let viewed = !self.thread_viewed(&key).is_viewed();
        self.set_thread_viewed(&key, viewed);
        let what = if key.starts_with(AI_PREFIX) {
            "answer"
        } else {
            "thread"
        };
        self.set_status(
            if viewed {
                format!("{what} viewed")
            } else {
                format!("{what} marked unviewed")
            },
            StatusSeverity::Success,
        );
        true
    }

    /// Mark every thread and AI answer viewed (or unviewed).
    pub(super) fn view_all_threads(&mut self, viewed: bool) {
        let ids = self.card_ids();
        if ids.is_empty() {
            self.set_status("no threads", StatusSeverity::Info);
            return;
        }
        let now = now_ms();
        let marks: Vec<ThreadViewMark> = ids
            .iter()
            .map(|thread_id| {
                let refs = self.card_comments(thread_id);
                let comments: Vec<CommentRef> = refs
                    .iter()
                    .map(|(id, mine)| CommentRef { id, mine: *mine })
                    .collect();
                threads::mark(thread_id, &comments, now)
            })
            .collect();
        let workspace = self.workspace_mut();
        workspace
            .viewed_threads
            .retain(|mark| !ids.contains(&mark.thread_id));
        if viewed {
            workspace.viewed_threads.extend(marks);
        }
        for thread_id in &ids {
            self.folds.hand.remove(thread_id);
        }
        self.request_save();
        self.persist_presentation(true);
        self.refresh_threads();
        self.set_status(
            format!(
                "{} thread{} marked {}",
                ids.len(),
                if ids.len() == 1 { "" } else { "s" },
                if viewed { "viewed" } else { "unviewed" }
            ),
            StatusSeverity::Success,
        );
    }

    /// Fold or open `thread_id` by hand: it stays so until it is marked viewed or unviewed, or
    /// (by configuration) a new comment comes.
    pub(super) fn fold_thread(&mut self, thread_id: &str, folded: bool) {
        let comments = self.card_comments(thread_id).len();
        self.folds.hand.insert(
            thread_id.to_owned(),
            ThreadFoldMark {
                folded,
                comments: Some(comments as u64),
            },
        );
        self.persist_presentation(true);
        self.refresh_threads();
    }

    /// Fold (or open) every thread and AI answer by hand.
    pub(super) fn fold_threads(&mut self, folded: bool) {
        for thread_id in self.card_ids() {
            let comments = self.card_comments(&thread_id).len();
            self.folds.hand.insert(
                thread_id,
                ThreadFoldMark {
                    folded,
                    comments: Some(comments as u64),
                },
            );
        }
        self.persist_presentation(true);
        self.refresh_threads();
    }

    /// After you resolve `thread_id`: marks it viewed, when configured.
    pub(super) fn resolved_by_you(&mut self, thread_id: &str, resolved: bool) {
        if resolved
            && self
                .services
                .conversation_config()
                .threads
                .resolve_marks_viewed
        {
            self.set_thread_viewed(thread_id, true);
        } else {
            self.refresh_threads();
        }
    }

    /// Folding and viewing across the review: every file folded or opened, every thread viewed,
    /// unviewed, folded or opened, and the next card not viewed. Returns whether `action` was
    /// one.
    pub(super) fn fold_and_view_action(&mut self, action: &str) -> bool {
        match action {
            "fold_files" | "open_files" => self.fold_files(action == "fold_files"),
            "unviewed_thread_next" => self.next_unviewed_card(),
            "view_threads" | "unview_threads" => self.view_all_threads(action == "view_threads"),
            "fold_threads" | "open_threads" => self.fold_threads(action == "fold_threads"),
            _ => return false,
        }
        true
    }

    /// Cards (threads and AI answers) viewed, and cards in all.
    pub(super) fn threads_progress(&self) -> (usize, usize) {
        let viewed = self
            .folds
            .threads
            .values()
            .filter(|look| look.viewed.is_viewed())
            .count();
        (viewed, self.folds.threads.len())
    }
}
