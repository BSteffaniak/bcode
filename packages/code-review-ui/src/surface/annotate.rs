//! Comments, threads, and AI questions on the surface.
//!
//! * Annotations load when the review opens (and re-open); every change goes through
//!   [`ReviewNotes`](crate::notes::ReviewNotes) and is applied to the document at once
//!   (`set_annotations`), so threads appear, change, and disappear before their calls finish.
//! * The composer is the document's composer item. Opening it moves the cursor and keyboard
//!   focus there; closing it returns both to the review.
//! * Asking Bcode records a pending exchange at once and puts the cursor on its card; the
//!   question is sent from the next poll and the card follows the linked session live, without
//!   leaving the review. Opening the session in Bcode (`Action::OpenSession`) remembers the
//!   exact cursor and scroll position to restore on return.

use super::{Focus, Review, ReviewSurface, TRANSIENT_WORKSPACE_ID, ThreadRows};
use crate::action::Action;
use crate::agent::{self, AskContext, AskSource};
use crate::composer::{Composer, ComposerButton, ComposerInput, ComposerMode};
use crate::context::UiContext;
use crate::loader::Message;
use crate::notes::{self, MutationResult, NoteScope};
use crate::rows::{AgentAction, ThreadAction, UNKNOWN_PLACE};
use crate::theme::ReviewTheme;
use bcode_code_review::document::{
    AnchorTarget, DocAnchor, ItemKey, LineKind, PairSide, ReviewItem,
};
use bcode_code_review_models::{
    REVIEW_AI_EXCHANGE_SCHEMA_VERSION, ReviewAiExchange, ReviewAiExchangeStatus, ReviewAnchorKind,
    ReviewLineSide, ReviewSuggestionStatus, ReviewWorkspace,
};
use bmux_keyboard::KeyStroke;
use bmux_tui::text::{Line, Span};
use bmux_tui_components::status_bar::StatusSeverity;
use bmux_tui_components::toast_stack::ToastSeverity;
use bmux_tui_components::tree_view::TreeViewItem;
use bmux_tui_components::virtual_list::{AnchorPolicy, Edge};

/// Footer status while a question is being sent to Bcode.
const ASKING_STATUS: &str = "asking Bcode…";

/// Keymap scope of the composer.
pub const COMPOSER_SCOPE: &str = "code-review-composer";

/// Recovery of the threads questions saved without one were asked from.
#[derive(Debug, Default)]
pub(super) struct ExchangeThreads {
    /// The annotations' and sessions' revisions the threads were last recovered at.
    pub(super) at: Option<(u64, u64)>,
    /// Threads (as the review tools name them) found in the sessions' earlier messages, by
    /// exchange id, until the exchanges are saved with them.
    pub(super) found: std::collections::BTreeMap<String, String>,
    /// Exchanges whose sessions' earlier messages were searched, or are being searched.
    pub(super) asked: std::collections::BTreeSet<String>,
}

impl ExchangeThreads {
    /// Note what a search of the sessions' earlier messages found; the threads are recovered
    /// with it at the next poll.
    pub(super) fn note_history(&mut self, found: Vec<(String, String)>, searched: Vec<String>) {
        self.found.extend(found);
        self.asked.extend(searched);
        self.at = None;
    }
}

/// History pages of a session searched for the threads of its earlier questions.
const EXCHANGE_HISTORY_PAGES: usize = 8;

/// The threads (as the review tools name them) `questions` — `(exchange id, asked question)`
/// — were asked from, found in the review prompts among `session`'s user messages: newest
/// first, at most [`EXCHANGE_HISTORY_PAGES`] history pages, stopping once every question is
/// found. A failed read ends the search with what was found.
async fn exchange_threads_in_history(
    host: &dyn crate::host::ReviewHost,
    session: String,
    mut questions: Vec<(String, String)>,
) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let mut older = None;
    for _ in 0..EXCHANGE_HISTORY_PAGES {
        let Ok(page) = host.user_messages(session.clone(), older.take()).await else {
            break;
        };
        for text in &page.texts {
            let Some(thread) = agent::feed::thread_of(text) else {
                continue;
            };
            let question = agent::feed::question_of(text);
            // Messages are read newest first, so each one goes to the newest question asking
            // it that is still unmatched (questions are in the order they were asked).
            if let Some(at) = questions.iter().rposition(|(_, asked)| *asked == question) {
                let (exchange_id, _) = questions.remove(at);
                found.push((exchange_id, thread));
            }
        }
        if questions.is_empty() || page.older.is_none() {
            break;
        }
        older = page.older;
    }
    found
}

/// Milliseconds since the Unix epoch.
pub(super) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

impl ReviewSurface {
    /// The workspace annotations and viewed state belong to (a transient one when the surface
    /// was opened without one).
    pub(super) fn workspace_mut(&mut self) -> &mut ReviewWorkspace {
        let (repo, sources, title) = (&self.repo_path, &self.sources, &self.title);
        self.workspace.get_or_insert_with(|| ReviewWorkspace {
            id: TRANSIENT_WORKSPACE_ID.to_owned(),
            title: title.clone(),
            repo_root: repo.display().to_string(),
            sources: sources.clone(),
            created_at_ms: None,
            updated_at_ms: None,
            viewed_files: Vec::new(),
            archived_at_ms: None,
            group_viewed_marks: std::collections::BTreeMap::new(),
            viewed_marks: Vec::new(),
            viewed_threads: Vec::new(),
            reviewed_revisions: std::collections::BTreeMap::new(),
            presentation: None,
            stack_snapshots: Vec::new(),
        })
    }

    pub(super) fn note_scope(&mut self) -> NoteScope {
        NoteScope::for_workspace(self.workspace_mut())
    }

    /// List the review's annotations for the current document.
    pub(super) fn load_notes(&mut self, host: &UiContext) {
        let scope = self.note_scope();
        let services = self.services.clone();
        let inbox = self.inbox.clone();
        let generation = self.generation;
        host.spawn(Box::pin(async move {
            let result = notes::load(services, scope).await;
            inbox.push(Message::NotesLoaded { generation, result });
        }));
    }

    /// Start the next queued annotation call and every queued question.
    pub(super) fn pump_notes(&mut self, host: &UiContext) {
        if let Some(mutation) = self.notes.start_next() {
            let scope = self.note_scope();
            let services = self.services.clone();
            let inbox = self.inbox.clone();
            host.spawn(Box::pin(async move {
                let result = notes::run(services, scope, mutation).await;
                inbox.push(Message::NoteDone(result));
            }));
        }
        while let Some((exchange, asked)) = self.asks.pop_front() {
            if exchange.session_id.is_none() {
                self.fresh_asks.insert(exchange.exchange_id.clone());
            }
            let scope = self.note_scope();
            // A new session is bound to the review, so its review tools act on this review.
            let binding = self.assistant_binding(String::new());
            let services = self.services.clone();
            let inbox = self.inbox.clone();
            host.spawn(Box::pin(async move {
                let result = agent::ask(services, scope, exchange, asked, binding, now_ms()).await;
                inbox.push(Message::Asked(Box::new(result)));
            }));
        }
        let mut sessions: Vec<String> = self
            .notes
            .exchanges()
            .iter()
            .filter_map(|exchange| exchange.session_id.clone())
            .collect();
        sessions.extend(self.guide_thread_sessions());
        sessions.extend(self.fan_out_sessions());
        if self
            .agents
            .ensure(host, sessions.iter().map(String::as_str))
        {
            self.sync_notes();
        }
    }

    /// A finished annotation call.
    pub(super) fn finish_note(&mut self, result: MutationResult) {
        if let Some(error) = self.notes.finish(result) {
            self.toasts
                .push(ToastSeverity::Error, "Not saved", Some(error));
        }
        self.sync_notes();
    }

    /// A finished question: keep the exchange; its card follows the linked session.
    pub(super) fn finish_ask(
        &mut self,
        result: Result<ReviewAiExchange, Box<(ReviewAiExchange, String)>>,
    ) {
        // The footer said a question was on its way; it is no longer.
        if self
            .status
            .as_ref()
            .is_some_and(|status| status.text == ASKING_STATUS)
        {
            self.status = None;
        }
        match result {
            Ok(exchange) => {
                // A question that started its own session: follow every review tool call of
                // that session, including ones that finished before it was first observed.
                if self.fresh_asks.remove(&exchange.exchange_id)
                    && let Some(session) = &exchange.session_id
                {
                    self.reflection.follow_new_session(session);
                }
                self.notes.put_exchange(exchange);
            }
            Err(failed) => {
                let (exchange, error) = *failed;
                self.fresh_asks.remove(&exchange.exchange_id);
                self.notes.put_exchange(exchange);
                self.set_status("could not ask Bcode", StatusSeverity::Error);
                self.toasts
                    .push(ToastSeverity::Error, "Could not ask Bcode", Some(error));
            }
        }
        self.sync_notes();
    }

    /// Show the current annotations in the document when they changed.
    pub(super) fn sync_notes(&mut self) {
        let revision = self.notes.revision().wrapping_mul(2) | u64::from(self.hide_resolved);
        let Some(review) = self.review.as_mut() else {
            return;
        };
        if review.notes_applied == Some(revision) {
            return;
        }
        review.notes_applied = Some(revision);
        let mut annotations = self.notes.annotations();
        if self.hide_resolved {
            // A thread is resolved when every comment is (as the document decides).
            let open: std::collections::BTreeSet<String> = annotations
                .drafts
                .iter()
                .filter(|draft| draft.resolved_at_ms.is_none())
                .map(|draft| draft.thread_id.clone())
                .collect();
            // Questions asked from a hidden thread hide with it.
            let hidden: std::collections::BTreeSet<String> = annotations
                .drafts
                .iter()
                .filter(|draft| !open.contains(&draft.thread_id))
                .map(|draft| draft.thread_id.clone())
                .collect();
            annotations
                .drafts
                .retain(|draft| open.contains(&draft.thread_id));
            annotations.exchanges.retain(|exchange| {
                exchange
                    .thread_id
                    .as_ref()
                    .is_none_or(|thread_id| !hidden.contains(thread_id))
            });
        }
        review.doc.set_annotations(&annotations);
        review.note_splices();
        review.threads.borrow_mut().revision = None;
        review.marks_revision = None;
        self.refresh_threads();
    }

    // ----------------------------------------------------------------------------------------
    // Composer
    // ----------------------------------------------------------------------------------------

    /// Open the composer at `anchor` and focus it.
    pub(super) fn open_composer(&mut self, anchor: DocAnchor, mode: ComposerMode, text: &str) {
        let Some(review) = self.review.as_mut() else {
            return;
        };
        // Replying to, editing in, or asking about a thread or AI answer: under it, wherever
        // its anchor is (a thread on a pull request as a whole has no line to go to).
        let on_card = review
            .cursor
            .clone()
            .filter(|key| matches!(key, ItemKey::Thread { .. } | ItemKey::AgentThread { .. }));
        let about_card = matches!(
            mode,
            ComposerMode::Reply { .. } | ComposerMode::Edit { .. } | ComposerMode::Ask
        );
        match on_card.filter(|_| about_card) {
            Some(after) => review.doc.open_composer_after(anchor.clone(), after),
            None => review.doc.open_composer(anchor.clone()),
        }
        review.note_splices();
        if let Some(index) = review.doc.index_of(&ItemKey::Composer) {
            review.set_cursor(index, AnchorPolicy::EnsureVisibleFrom(Edge::Bottom));
        }
        self.composer = Some(Composer::new(anchor, mode, text));
        self.focus = Focus::Composer;
    }

    /// Close the composer; the cursor returns to the commented line.
    pub(super) fn close_composer(&mut self) {
        let Some(composer) = self.composer.take() else {
            return;
        };
        self.focus = Focus::Review;
        let Some(review) = self.review.as_mut() else {
            return;
        };
        review.doc.close_composer();
        review.note_splices();
        review.selection = None;
        let back = match &composer.mode {
            ComposerMode::Reply { thread_id } => Some(ItemKey::Thread {
                thread_id: thread_id.clone(),
            }),
            _ => anchor_key(&review.doc, &composer.anchor),
        };
        if let Some(index) = back.and_then(|key| review.doc.index_of(&key)) {
            review.set_cursor(index, AnchorPolicy::EnsureVisibleFrom(Edge::Bottom));
        }
    }

    /// Submit the composer the other way: a reply to a pull request thread sent now instead of
    /// held, or held instead of sent.
    pub(super) fn submit_composer_alternate(&mut self) {
        self.submit_with(true);
    }

    /// Submit the composer.
    pub(super) fn submit_composer(&mut self) {
        self.submit_with(false);
    }

    fn submit_with(&mut self, alternate: bool) {
        let Some(composer) = self.composer.as_ref() else {
            return;
        };
        let text = composer.text();
        if text.trim().is_empty() {
            self.close_composer();
            self.set_status("empty comment discarded", StatusSeverity::Info);
            return;
        }
        let anchor = composer.anchor.clone();
        let mode = composer.mode.clone();
        let classify = (composer.kind, composer.severity);
        let remote_reply = composer.remote_reply;
        let thread = composer.thread.clone();
        let bypass = composer.bypass == Some(true);
        self.close_composer();
        let now = now_ms();
        let look = match mode {
            ComposerMode::Comment | ComposerMode::Reply { .. } => {
                Some(bcode_code_review_models::LookKind::Commented)
            }
            ComposerMode::Ask => Some(bcode_code_review_models::LookKind::Asked),
            ComposerMode::Edit { .. } | ComposerMode::Conversation { .. } => None,
        };
        if let (Some(kind), Some(file)) = (look, anchor.file.as_ref()) {
            self.record_look(file, kind);
        }
        let result = match mode {
            ComposerMode::Comment => {
                let local = self.draft_at(&anchor, text, Some(classify), now);
                self.guide_comment_drafted(&anchor, local);
                Ok("draft saved")
            }
            ComposerMode::Reply { thread_id } if remote_reply.is_some() => {
                let send_now = (remote_reply
                    == Some(crate::config::conversation::ReplyMode::SendNow))
                    != alternate;
                self.reply_remote(&thread_id, text, send_now)
            }
            ComposerMode::Conversation { pull, .. } => self.post_conversation_comment(&pull, text),
            ComposerMode::Reply { thread_id } => {
                match self
                    .notes
                    .thread(&thread_id)
                    .first()
                    .map(|first| first.anchor.clone())
                {
                    Some(anchor) => {
                        self.notes
                            .add_draft(anchor, text, Some(thread_id), None, now);
                        Ok("reply saved")
                    }
                    None => Err("the thread no longer exists".to_owned()),
                }
            }
            ComposerMode::Edit { comment_id } => self
                .notes
                .update_draft(&comment_id, text)
                .map(|()| "comment updated"),
            ComposerMode::Ask => {
                let guided = self.guide_composed(&anchor, text.clone());
                if guided.is_none() {
                    self.ask_about(&anchor, text, now, thread.as_deref(), bypass);
                }
                Ok(guided.unwrap_or(ASKING_STATUS))
            }
        };
        match result {
            Ok(message) => self.set_status(message, StatusSeverity::Success),
            Err(error) => self.set_status(error, StatusSeverity::Error),
        }
        self.sync_notes();
    }

    /// Draft a new comment at `anchor`, keeping the uncommitted content it is on. Returns its
    /// local id.
    pub(super) fn draft_at(
        &mut self,
        anchor: &DocAnchor,
        body: String,
        classify: Option<(
            bcode_code_review_models::ReviewThreadKind,
            bcode_code_review_models::ReviewThreadSeverity,
        )>,
        now: u64,
    ) -> String {
        let draft = self.persisted_anchor(anchor);
        let local = self.notes.add_draft(draft, body, None, classify, now);
        let pin = self
            .review
            .as_ref()
            .and_then(|review| review.doc.pin_request(anchor));
        self.notes.pin_draft(&local, pin);
        local
    }

    /// Keys while the composer has focus.
    pub(super) fn composer_key(&mut self, stroke: KeyStroke, host: &UiContext) -> Action {
        let action = host.keymap_action(COMPOSER_SCOPE, stroke);
        let action = action
            .as_deref()
            .map(|action| action.strip_prefix("bcode.code_review.").unwrap_or(action));
        let Some(composer) = self.composer.as_mut() else {
            self.focus = Focus::Review;
            return Action::Redraw;
        };
        // Open suggestions take their keys before the composer's bindings.
        if composer.completion_key(stroke).is_some() {
            return Action::Redraw;
        }
        match action {
            Some("composer_submit") => self.submit_composer(),
            Some("composer_cancel") => {
                self.close_composer();
                self.set_status("comment canceled", StatusSeverity::Info);
            }
            Some("composer_preview") => self.composer_button(ComposerButton::Preview),
            Some("composer_switch") => composer.switch(),
            Some("composer_kind") => {
                composer.kind = notes::next_kind(composer.kind);
                composer.touch();
            }
            Some("composer_severity") => {
                composer.severity = notes::next_severity(composer.severity);
                composer.touch();
            }
            // A question's model and effort are those of the session it goes to.
            Some("composer_model") if composer.mode == ComposerMode::Ask => {
                let target = self.composer_target();
                self.link
                    .requests
                    .push(crate::assistant::LinkRequest::Model(target));
            }
            Some("composer_effort") if composer.mode == ComposerMode::Ask => {
                let target = self.composer_target();
                self.link
                    .requests
                    .push(crate::assistant::LinkRequest::Effort(target));
            }
            _ => match composer.key(stroke) {
                ComposerInput::Submit => self.submit_composer(),
                ComposerInput::Edited => self.complete_paths(host),
                ComposerInput::Ignored => return Action::None,
            },
        }
        Action::Redraw
    }

    /// Search paths for the composer's `@word` after an edit, when it changed.
    pub(super) fn complete_paths(&mut self, host: &UiContext) {
        let Some(request) = self
            .composer
            .as_mut()
            .and_then(Composer::refresh_completion)
        else {
            return;
        };
        let services = self.services.clone();
        let inbox = self.inbox.clone();
        let search = bcode_code_review_models::ReviewFilesSearchRequest {
            repo_path: self.repo_path.display().to_string(),
            query: request.query,
            revision: Some(bcode_code_review_models::RevisionRef::WorkingTree),
            cursor: None,
            limit: Some(u32::from(crate::path_completion::MAX_SUGGESTIONS)),
        };
        host.spawn(Box::pin(async move {
            let result = services.call(search).await.map_err(|error| error.message);
            inbox.push(Message::PathCompletions {
                generation: request.generation,
                result,
            });
        }));
    }

    /// A clicked composer button.
    pub(super) fn composer_button(&mut self, button: ComposerButton) {
        let Some(composer) = self.composer.as_mut() else {
            return;
        };
        self.focus = Focus::Composer;
        match button {
            ComposerButton::Submit => self.submit_composer(),
            ComposerButton::Alternate => self.submit_composer_alternate(),
            ComposerButton::Switch => composer.switch(),
            ComposerButton::Preview => {
                composer.preview = !composer.preview;
                composer.touch();
            }
            ComposerButton::Cancel => self.close_composer(),
            ComposerButton::Model => {
                let target = self.composer_target();
                self.link
                    .requests
                    .push(crate::assistant::LinkRequest::Model(target));
            }
            ComposerButton::Bypass => self.toggle_composer_bypass(),
            ComposerButton::Suggestion(index) => composer.accept_suggestion(index),
        }
    }

    /// Anchor of a new comment from the cursor: the selected range, else the cursor's line or
    /// file header.
    pub(super) fn cursor_anchor(&self) -> Option<DocAnchor> {
        let review = self.review.as_ref()?;
        if let Some(selection) = &review.selection {
            let end = if selection.follow {
                review.cursor.as_ref()?
            } else {
                &selection.end
            };
            if let Some(anchor) = review.doc.range_anchor(&selection.anchor, end) {
                return Some(anchor);
            }
        }
        review.doc.anchor_for(review.cursor.as_ref()?)
    }

    /// Start a comment (or a question) at the cursor; on a thread, reply to it; asking on an AI
    /// answer asks a follow-up in its session.
    pub(super) fn start_comment(&mut self, ask: bool) {
        if ask && self.agent_at_cursor().is_some() {
            self.follow_up();
            return;
        }
        if self.thread_at_cursor().is_some() {
            let action = if ask {
                ThreadAction::Ask
            } else {
                ThreadAction::Reply
            };
            self.thread_action(action);
            return;
        }
        // An older version's lines take no comment: a forge cannot anchor to them.
        let on_line = self
            .review
            .as_ref()
            .and_then(|review| match &review.cursor {
                Some(key @ (ItemKey::Line { .. } | ItemKey::LinePair { .. })) => {
                    key.file().cloned()
                }
                _ => None,
            });
        if let Some(file) = on_line
            && self.refuse_historical(&file)
        {
            return;
        }
        match self.cursor_anchor() {
            Some(anchor) => {
                let mode = if ask {
                    ComposerMode::Ask
                } else {
                    ComposerMode::Comment
                };
                self.open_composer(anchor, mode, "");
            }
            None => self.set_status(
                "move to a diff line or file header to comment",
                StatusSeverity::Warning,
            ),
        }
    }

    /// A file-level or review-level comment.
    pub(super) fn start_scoped_comment(&mut self, file: bool) {
        self.start_scoped(file, ComposerMode::Comment);
    }

    /// Ask Bcode about the cursor's file.
    pub(super) fn ask_about_file(&mut self) {
        self.start_scoped(true, ComposerMode::Ask);
    }

    /// Show only the cursor file's header, or its content again.
    pub(super) fn toggle_file_collapsed(&mut self) {
        let Some(review) = self.review.as_mut() else {
            return;
        };
        let Some(file) = review.cursor_file() else {
            self.set_status("move into a file to collapse it", StatusSeverity::Warning);
            return;
        };
        let collapsed = !review.doc.is_collapsed(&file);
        review.doc.set_collapsed(&file, collapsed);
        review.note_splices();
        let header = ItemKey::FileHeader(file);
        if let Some(index) = review.doc.index_of(&header) {
            review.set_cursor(index, AnchorPolicy::EnsureVisibleFrom(Edge::Top));
        }
        self.persist_presentation(true);
    }

    /// Copy the cursor file's path.
    pub(super) fn copy_file_path(&mut self) {
        let Some(path) = self
            .review
            .as_ref()
            .and_then(super::Review::cursor_file)
            .map(|file| file.path.clone())
        else {
            self.set_status("move into a file to copy its path", StatusSeverity::Warning);
            return;
        };
        self.clipboard = Some((path, "path"));
    }

    fn start_scoped(&mut self, file: bool, mode: ComposerMode) {
        let Some(review) = self.review.as_ref() else {
            return;
        };
        let anchor = if file {
            let Some(file) = review.cursor_file() else {
                self.set_status("move into a file to comment on it", StatusSeverity::Warning);
                return;
            };
            DocAnchor {
                head_oid: review.doc.head_oid(&file),
                blob_oid: None,
                other_blob_oid: None,
                file: Some(file),
                target: AnchorTarget::File,
            }
        } else {
            DocAnchor::review()
        };
        self.open_composer(anchor, mode, "");
    }

    // ----------------------------------------------------------------------------------------
    // Threads and AI answers
    // ----------------------------------------------------------------------------------------

    /// Thread id of the cursor item.
    pub(super) fn thread_at_cursor(&self) -> Option<String> {
        match self.review.as_ref()?.cursor.as_ref()? {
            ItemKey::Thread { thread_id } => Some(thread_id.clone()),
            _ => None,
        }
    }

    pub(super) fn agent_at_cursor(&self) -> Option<String> {
        let review = self.review.as_ref()?;
        match review.doc.item(review.cursor_index)? {
            ReviewItem::AgentThread(agent) => agent.exchange_id.clone(),
            _ => None,
        }
    }

    /// Run a thread action on the cursor's thread.
    pub(super) fn thread_action(&mut self, action: ThreadAction) -> Option<Action> {
        if action == ThreadAction::Fold {
            self.fold();
            return None;
        }
        if action == ThreadAction::Viewed {
            if !self.toggle_thread_viewed() {
                self.set_status("move to a thread first", StatusSeverity::Warning);
            }
            return None;
        }
        if action == ThreadAction::ShowAll {
            match self.thread_at_cursor() {
                Some(thread_id) => self.toggle_thread_expanded(thread_id),
                None => self.set_status("move to a thread first", StatusSeverity::Warning),
            }
            return None;
        }
        if let Some(thread_id) = self.thread_at_cursor()
            && self.remote_thread_action(&thread_id, action, None)
        {
            return None;
        }
        if self.refuse_external_thread() {
            return None;
        }
        let Some(thread_id) = self.thread_at_cursor() else {
            self.set_status("move to a thread first", StatusSeverity::Warning);
            return None;
        };
        self.local_thread_action(thread_id, action)
    }

    fn local_thread_action(&mut self, thread_id: String, action: ThreadAction) -> Option<Action> {
        let comments = self.notes.thread(&thread_id);
        let first = comments.first().map(|comment| (*comment).clone());
        let latest = comments.last().map(|comment| (*comment).clone());
        let first = first?;
        let key = ItemKey::Thread {
            thread_id: thread_id.clone(),
        };
        let anchor = self.anchor_now(&key, &first.anchor);
        // A thread of a series group must reply in that group; without it loaded the reply
        // could not record where it belongs. Other threads keep working when their file left
        // the diff.
        if first.anchor.kind != ReviewAnchorKind::Review
            && anchor.file.is_none()
            && self
                .review
                .as_ref()
                .is_some_and(|review| review.doc.anchor_group(&first.anchor).is_some())
            && matches!(
                action,
                ThreadAction::Reply | ThreadAction::Edit | ThreadAction::Ask
            )
        {
            self.set_status(
                "the thread's commit group is not loaded",
                StatusSeverity::Warning,
            );
            return None;
        }
        let result = match action {
            ThreadAction::Reply => {
                self.open_composer(anchor, ComposerMode::Reply { thread_id }, "");
                Ok(None)
            }
            ThreadAction::Edit => match latest {
                Some(latest) if notes::is_local(&latest.comment_id) => {
                    Err("this comment is still being saved; try again after save".to_owned())
                }
                Some(latest) => {
                    self.open_composer(
                        anchor,
                        ComposerMode::Edit {
                            comment_id: latest.comment_id,
                        },
                        &latest.body,
                    );
                    Ok(None)
                }
                None => Ok(None),
            },
            ThreadAction::Delete => latest.map_or(Ok(None), |latest| {
                self.notes
                    .delete_draft(&latest.comment_id)
                    .map(|()| Some("comment deleted"))
            }),
            ThreadAction::Resolve => self.resolve_local(&thread_id, first.resolved_at_ms.is_none()),
            ThreadAction::Ask => {
                self.open_composer(anchor, ComposerMode::Ask, "");
                if let Some(composer) = self.composer.as_mut() {
                    composer.thread = Some(thread_id);
                }
                Ok(None)
            }
            ThreadAction::Fold => {
                self.fold();
                return None;
            }
            ThreadAction::Accept => {
                self.decide_suggestion(ReviewSuggestionStatus::Accepted);
                return None;
            }
            ThreadAction::Refine => {
                self.decide_suggestion(ReviewSuggestionStatus::Refining);
                return None;
            }
            ThreadAction::Reject => {
                self.decide_suggestion(ReviewSuggestionStatus::Rejected);
                return None;
            }
            ThreadAction::Open => {
                self.set_status("this thread has no web page", StatusSeverity::Info);
                return None;
            }
            ThreadAction::Viewed | ThreadAction::ShowAll => return None,
        };
        match result {
            Ok(Some(message)) => self.set_status(message, StatusSeverity::Success),
            Ok(None) => {}
            Err(error) => self.set_status(error, StatusSeverity::Warning),
        }
        self.sync_notes();
        None
    }

    /// Show the long comments of thread `thread_id` in full, or cut them again.
    fn toggle_thread_expanded(&mut self, thread_id: String) {
        if !self.folds.expanded.remove(&thread_id) {
            self.folds.expanded.insert(thread_id);
        }
        self.folds.revision = self.folds.revision.wrapping_add(1);
    }

    /// Resolve (or reopen) your own thread `thread_id`.
    fn resolve_local(
        &mut self,
        thread_id: &str,
        resolved: bool,
    ) -> Result<Option<&'static str>, String> {
        self.notes.resolve(thread_id, resolved, now_ms())?;
        self.sync_notes();
        self.resolved_by_you(thread_id, resolved);
        Ok(Some(if resolved {
            "thread resolved"
        } else {
            "thread reopened"
        }))
    }

    /// Cycle the cursor thread's kind or severity.
    pub(super) fn classify_thread(&mut self, severity: bool) {
        if self.refuse_external_thread() {
            return;
        }
        let Some(thread_id) = self.thread_at_cursor() else {
            self.set_status("move to a thread first", StatusSeverity::Warning);
            return;
        };
        let Some((kind, level)) = self
            .notes
            .thread(&thread_id)
            .first()
            .map(|first| (first.thread_kind, first.severity))
        else {
            return;
        };
        let (kind, level) = if severity {
            (kind, notes::next_severity(level))
        } else {
            (notes::next_kind(kind), level)
        };
        if let Err(error) = self.notes.classify(&thread_id, kind, level) {
            self.set_status(error, StatusSeverity::Warning);
        }
        self.sync_notes();
    }

    /// Run an AI answer action on the cursor's answer.
    pub(super) fn agent_action(&mut self, action: AgentAction) -> Option<Action> {
        match action {
            AgentAction::Accept => self.decide_suggestion(ReviewSuggestionStatus::Accepted),
            AgentAction::Refine => self.decide_suggestion(ReviewSuggestionStatus::Refining),
            AgentAction::Reject => self.decide_suggestion(ReviewSuggestionStatus::Rejected),
            AgentAction::FollowUp => self.follow_up(),
            AgentAction::Suggest => self.suggest_from_answer(),
            AgentAction::Draft => self.draft_from_answer(),
            AgentAction::Copy => self.copy_answer(),
            AgentAction::Bypass => self.toggle_card_bypass(),
            AgentAction::Model => {
                let target = self.card_at_cursor().map_or(
                    crate::assistant::models::Target::AppDefault,
                    |(_, session)| crate::assistant::models::Target::Session(session),
                );
                self.link
                    .requests
                    .push(crate::assistant::LinkRequest::Model(target));
            }
            AgentAction::Open | AgentAction::Retry | AgentAction::Delete => {
                return self.exchange_action(action);
            }
            AgentAction::Allow
            | AgentAction::Always
            | AgentAction::AlwaysHosts
            | AgentAction::Decline
            | AgentAction::Never
            | AgentAction::Stop
            | AgentAction::Toggle(_) => self.feed_action(action),
            // Guide cards show only in the assistant's conversation.
            AgentAction::GuideSection(_) | AgentAction::GuideOpen => {}
        }
        None
    }

    /// Open, retry, or delete the cursor's exchange.
    fn exchange_action(&mut self, action: AgentAction) -> Option<Action> {
        let Some(exchange_id) = self.agent_at_cursor() else {
            self.set_status("move to an AI answer first", StatusSeverity::Warning);
            return None;
        };
        let session = self
            .notes
            .exchange(&exchange_id)
            .and_then(|exchange| exchange.session_id.clone());
        match action {
            AgentAction::Open => {
                let Some(session) = session else {
                    self.set_status(
                        "this question has no linked session yet",
                        StatusSeverity::Warning,
                    );
                    return None;
                };
                return self.open_session(&session);
            }
            AgentAction::Retry => {
                if let Some(session) = session {
                    self.agents.retry(&session);
                }
            }
            AgentAction::Delete => {
                if let Err(error) = self.notes.delete_exchange(&exchange_id) {
                    self.set_status(error, StatusSeverity::Warning);
                }
            }
            _ => {}
        }
        self.sync_notes();
        None
    }

    /// Ask Bcode about `anchor`: record a pending exchange and queue the question. When the
    /// anchor already has a linked session (an earlier question, or a linked thread), the
    /// question is a follow-up in that session.
    pub(super) fn ask_question(&mut self, anchor: &DocAnchor, question: String, now: u64) {
        self.ask_about(anchor, question, now, None, false);
    }

    /// The session a question about `anchor`, asked from the thread `thread` when it is, goes
    /// to: the latest session of a question asked from that thread, else of the anchor's
    /// latest question (not one shown with another thread), else a linked thread's; `None`
    /// when the question starts a new session.
    fn anchor_session(&self, anchor: &DocAnchor, thread: Option<&str>) -> Option<String> {
        let thread = thread.map(|thread| self.notes.current_thread_id(thread));
        if let Some(thread) = &thread
            && let Some(session) = self
                .notes
                .exchanges()
                .iter()
                .rev()
                .filter(|exchange| exchange.thread_id.as_ref() == Some(thread))
                .find_map(|exchange| exchange.session_id.clone())
        {
            return Some(session);
        }
        let place = self.persisted_anchor(anchor);
        self.notes
            .exchanges()
            .iter()
            .rev()
            .filter(|exchange| exchange.anchor.same_place(&place))
            .filter(|exchange| {
                thread.is_none()
                    || self
                        .notes
                        .exchange_thread(exchange)
                        .is_none_or(|owner| Some(owner) == thread.as_deref())
            })
            .find_map(|exchange| exchange.session_id.clone())
            .or_else(|| {
                self.notes
                    .drafts()
                    .iter()
                    .filter(|draft| draft.anchor.same_place(&place))
                    .find_map(|draft| draft.session_id.clone())
            })
    }

    /// Recover the thread questions saved without one were asked from, and save it with them:
    /// from the review prompt of each question's turn in what its card already observes of its
    /// session (a bounded window), else in the session's earlier messages
    /// ([`Self::search_exchange_history`]), mapped to the thread the review holds under that id;
    /// and a question without a thread of its own, in the same session and on the same anchor
    /// as one asked from a thread, goes with that thread (a follow-up asked from its card).
    /// Returns whether any changed.
    pub(super) fn recover_exchange_threads(&mut self) -> bool {
        let at = (self.notes.revision(), self.agents.revision());
        if self.exchange_threads.at == Some(at) {
            return false;
        }
        self.exchange_threads.at = Some(at);
        let unowned = |exchange: &&ReviewAiExchange| {
            exchange.thread_id.is_none() && exchange.status != ReviewAiExchangeStatus::Pending
        };
        let mut found: Vec<(String, String)> = self
            .notes
            .exchanges()
            .iter()
            .filter(unowned)
            .filter_map(|exchange| {
                let observed = self
                    .agents
                    .state(exchange.session_id.as_deref()?)
                    .and_then(|state| state.feed.turn_for(&exchange.question))
                    .and_then(|(_, turn)| turn.thread.as_deref());
                let tool_id = observed.or_else(|| {
                    self.exchange_threads
                        .found
                        .get(&exchange.exchange_id)
                        .map(String::as_str)
                })?;
                let thread = self.notes.thread_for_tool_id(tool_id)?;
                Some((exchange.exchange_id.clone(), thread))
            })
            .collect();
        let exchanges = self.notes.exchanges();
        for exchange in exchanges.iter().filter(unowned) {
            if found.iter().any(|(id, _)| *id == exchange.exchange_id) {
                continue;
            }
            let Some(session) = exchange.session_id.as_deref() else {
                continue;
            };
            let sibling = exchanges.iter().find_map(|other| {
                let thread = other.thread_id.clone().or_else(|| {
                    found
                        .iter()
                        .find(|(id, _)| *id == other.exchange_id)
                        .map(|(_, thread)| thread.clone())
                })?;
                (other.session_id.as_deref() == Some(session)
                    && other.anchor.same_place(&exchange.anchor))
                .then_some(thread)
            });
            if let Some(thread) = sibling {
                found.push((exchange.exchange_id.clone(), thread));
            }
        }
        let mut changed = false;
        for (exchange_id, thread) in found {
            changed |= self.notes.record_exchange_thread(&exchange_id, &thread);
            self.exchange_threads.found.remove(&exchange_id);
        }
        changed
    }

    /// Search the earlier messages of the sessions of questions still saved without the thread
    /// they were asked from, once per question and only after the card observed its session
    /// without finding it: a bounded number of history pages, newest first, read without
    /// changing the session; what is found is saved by [`Self::recover_exchange_threads`].
    pub(super) fn search_exchange_history(&mut self, host: &UiContext) {
        let mut wanted: std::collections::BTreeMap<String, Vec<(String, String)>> =
            std::collections::BTreeMap::new();
        for exchange in self.notes.exchanges() {
            if exchange.thread_id.is_some()
                || exchange.status == ReviewAiExchangeStatus::Pending
                || self.exchange_threads.asked.contains(&exchange.exchange_id)
            {
                continue;
            }
            let Some(session) = exchange.session_id.clone() else {
                continue;
            };
            // Only once the card observes its session, and the question is not in that
            // window (which recovers it without a read).
            let Some(state) = self
                .agents
                .state(&session)
                .filter(|state| state.phase != crate::agent::AgentPhase::Waiting)
            else {
                continue;
            };
            if state.feed.turn_for(&exchange.question).is_some() {
                continue;
            }
            wanted.entry(session).or_default().push((
                exchange.exchange_id.clone(),
                crate::agent::feed::asked_question(&exchange.question),
            ));
        }
        for (session, mut questions) in wanted {
            questions.sort_by_cached_key(|(id, _)| {
                self.notes
                    .exchanges()
                    .iter()
                    .find(|exchange| exchange.exchange_id == *id)
                    .map(|exchange| exchange.created_at_ms)
            });
            self.exchange_threads
                .asked
                .extend(questions.iter().map(|(id, _)| id.clone()));
            let services = std::sync::Arc::clone(host.host());
            let inbox = self.inbox.clone();
            host.spawn(Box::pin(async move {
                let searched = questions.iter().map(|(id, _)| id.clone()).collect();
                let found =
                    exchange_threads_in_history(services.as_ref(), session, questions).await;
                inbox.push(Message::ExchangeHistory { found, searched });
            }));
        }
    }

    /// The session the question being written goes to, when it is a follow-up.
    #[must_use]
    pub fn composer_session(&self) -> Option<String> {
        self.composer
            .as_ref()
            .filter(|composer| composer.mode == ComposerMode::Ask)
            .and_then(|composer| self.anchor_session(&composer.anchor, composer.thread.as_deref()))
    }

    /// What the question composer's model and effort choices apply to: the follow-up's
    /// session, else the app default its new session gets.
    fn composer_target(&self) -> crate::assistant::models::Target {
        self.composer_session().map_or(
            crate::assistant::models::Target::AppDefault,
            crate::assistant::models::Target::Session,
        )
    }

    /// [`Self::ask_question`], asked from the thread `thread_id` (local or a pull request's):
    /// the thread's comments, state, and where it was written go with the question.
    pub(super) fn ask_about(
        &mut self,
        anchor: &DocAnchor,
        question: String,
        now: u64,
        thread_id: Option<&str>,
        bypass: bool,
    ) {
        self.next_exchange += 1;
        let draft_anchor = self.persisted_anchor(anchor);
        let session = self.anchor_session(anchor, thread_id);
        let owner = thread_id.map(|thread_id| self.notes.current_thread_id(thread_id));
        let exchange_id = format!("exchange-{now}-{}", self.next_exchange);
        let exchange = ReviewAiExchange {
            schema_version: REVIEW_AI_EXCHANGE_SCHEMA_VERSION,
            exchange_id,
            anchor: draft_anchor,
            thread_id: owner,
            question: question.clone(),
            session_id: session,
            status: ReviewAiExchangeStatus::Pending,
            error: None,
            created_at_ms: now,
            updated_at_ms: now,
        };
        let thread = thread_id.and_then(|thread_id| self.ask_thread(thread_id));
        let path = thread
            .as_ref()
            .and_then(|thread| thread.written_on.as_ref())
            .map_or_else(
                || exchange.anchor.file_path.clone(),
                |written| written.path.clone(),
            );
        let (threads, threads_omitted) =
            self.other_threads_in_group(&path, thread_id, exchange.anchor.group.as_ref());
        let context = AskContext {
            title: self.title.clone(),
            repo: self.repo_path.clone(),
            sources: self
                .sources
                .iter()
                .filter(|source| source.included)
                .map(|source| source.label.clone())
                .collect(),
            selected_source: exchange.anchor.source_id.as_ref().map(|id| AskSource {
                id: exchange.anchor.group.as_ref().map_or_else(
                    || id.clone(),
                    bcode_code_review_models::ReviewGroupKey::selector,
                ),
                label: self.source_label(id),
            }),
            threads,
            threads_omitted,
            threads_on: path,
            path: exchange.anchor.file_path.clone(),
            old: anchor_range(anchor, ReviewLineSide::Old),
            new: anchor_range(anchor, ReviewLineSide::New),
            lines: self.anchor_lines(anchor),
            thread,
            question,
        };
        self.notes.put_exchange(exchange.clone());
        let exchange_id = exchange.exchange_id.clone();
        let asked = agent::Asked {
            prompt: agent::prompt(&context),
            title: agent::session_title(&context),
            bypass,
            pin: self
                .review
                .as_ref()
                .and_then(|review| review.doc.pin_request(anchor)),
        };
        self.asks.push_back((exchange, asked));
        self.sync_notes();
        self.focus_card(&exchange_id);
    }

    /// The series group a draft belongs to: its own, or the one a legacy draft without one
    /// belongs to. `None` for drafts outside every series.
    pub(super) fn draft_group(
        &self,
        anchor: &bcode_code_review_models::DraftAnchor,
    ) -> Option<bcode_code_review_models::ReviewGroupKey> {
        self.review.as_ref().map_or_else(
            || anchor.group.clone(),
            |review| review.doc.anchor_group(anchor),
        )
    }

    /// The other threads on `path` (or the review, for the review-level path) a question lists:
    /// the review's own and its pull requests', one line each, without `except`; and how many
    /// were left out past [`agent::MAX_PROMPT_THREADS`].
    pub(super) fn other_threads_in_group(
        &self,
        path: &str,
        except: Option<&str>,
        group: Option<&bcode_code_review_models::ReviewGroupKey>,
    ) -> (Vec<String>, usize) {
        let mut seen = std::collections::BTreeSet::new();
        let local = self
            .notes
            .drafts()
            .iter()
            .filter(|draft| draft.anchor.reply_to.is_none())
            .filter(|draft| {
                draft.anchor.file_path == path
                    && self.draft_group(&draft.anchor).as_ref() == group
                    && seen.insert(&draft.thread_id)
            })
            .filter(|draft| Some(draft.thread_id.as_str()) != except)
            .filter_map(|draft| self.notes.thread(&draft.thread_id).first().copied())
            .map(|first| {
                format!(
                    "{} (thread id {}): {}",
                    self.thread_place(&first.thread_id, &first.anchor),
                    first.thread_id,
                    first.body.trim()
                )
            });
        let review_level = path == bcode_code_review::document::REVIEW_LEVEL_PATH;
        let remote = self
            .notes
            .remote_threads()
            .iter()
            .filter(|(thread_id, _)| Some(thread_id.as_str()) != except)
            .filter(|_| group.is_none())
            .filter(|(thread_id, info)| {
                info.thread.anchor.path == path
                    || self.notes.thread(thread_id).first().is_some_and(|first| {
                        first.anchor.file_path == path
                            || (review_level && first.anchor.kind == ReviewAnchorKind::Review)
                    })
            })
            .map(|(_, info)| {
                let written = &info.thread.anchor;
                let lines = written
                    .original_line
                    .or(written.line)
                    .map_or_else(String::new, |line| format!(":{line}"));
                let mut state = Vec::new();
                if info.outdated {
                    state.push("outdated");
                }
                if info.resolved {
                    state.push("resolved");
                }
                let state = if state.is_empty() {
                    String::new()
                } else {
                    format!(", {}", state.join(", "))
                };
                let first = info.thread.comments.first();
                format!(
                    "{}{lines} by {} ({} {}#{}{state}; thread id {}): {}",
                    written.path,
                    first.map_or("unknown", |comment| comment.author.login.as_str()),
                    info.provider_label,
                    info.repository,
                    info.number,
                    info.tool_id(),
                    first.map_or("", |comment| comment.body.trim()),
                )
            });
        let all: Vec<String> = local.chain(remote).collect();
        let omitted = all.len().saturating_sub(agent::MAX_PROMPT_THREADS);
        (
            all.into_iter().take(agent::MAX_PROMPT_THREADS).collect(),
            omitted,
        )
    }

    /// The thread `thread_id` as a question asked from it carries it.
    pub(super) fn ask_thread(&self, thread_id: &str) -> Option<agent::AskThread> {
        let comments = self.notes.thread(thread_id);
        let first = comments.first()?;
        let shown_at = self.thread_place(thread_id, &first.anchor);
        if let Some(info) = self.notes.remote(thread_id) {
            let written = &info.thread.anchor;
            let lines = written
                .original_line
                .map(|end| (written.original_start_line.unwrap_or(end), end));
            let shown_at = format!(
                "{} ({})",
                if shown_at == "review" {
                    "the whole review"
                } else {
                    shown_at.as_str()
                },
                match info.placement {
                    bcode_code_review::conversation::Placement::Exact => "where it was written",
                    bcode_code_review::conversation::Placement::Moved => "moved with its code",
                    bcode_code_review::conversation::Placement::Near => {
                        "near its code: the lines it was on changed since"
                    }
                    bcode_code_review::conversation::Placement::OnFile => {
                        "on its file: its lines are gone from the code the review shows"
                    }
                    bcode_code_review::conversation::Placement::OnLayer => {
                        "on the pull request: the review no longer changes its file"
                    }
                }
            );
            return Some(agent::AskThread {
                origin: format!(
                    "a {} thread on pull request {}#{}",
                    info.provider_label, info.repository, info.number
                ),
                id: info.tool_id(),
                resolved: info.resolved,
                outdated: info.outdated,
                written_on: Some(agent::WrittenOn {
                    path: written.path.clone(),
                    lines: lines.filter(|_| !written.file_level),
                    old_side: written.side == bcode_code_review_models::DiffSide::Old,
                    commit: written.original_commit_oid.clone(),
                }),
                shown_at,
                comments: info
                    .thread
                    .comments
                    .iter()
                    .map(|comment| agent::AskComment {
                        author: comment.author.login.clone(),
                        body: comment.body.clone(),
                    })
                    .chain(
                        // Replies held for the next review, under the thread.
                        comments
                            .iter()
                            .filter(|comment| comment.anchor.reply_to.is_some())
                            .map(|comment| agent::AskComment {
                                author: "you (held reply, not sent yet)".to_owned(),
                                body: comment.body.clone(),
                            }),
                    )
                    .collect(),
                diff_hunk: written.diff_hunk.clone(),
                url: info.url.clone(),
            });
        }
        Some(self.ask_local_thread(thread_id, first, &comments, shown_at))
    }

    /// [`Self::ask_thread`] for a thread kept here: the reviewer's own, or an imported one.
    fn ask_local_thread(
        &self,
        thread_id: &str,
        first: &bcode_code_review_models::DraftComment,
        comments: &[&bcode_code_review_models::DraftComment],
        shown_at: String,
    ) -> agent::AskThread {
        let external = self.notes.external(thread_id);
        let place = self.review.as_ref().and_then(|review| {
            review.doc.place_of(&ItemKey::Thread {
                thread_id: thread_id.to_owned(),
            })
        });
        let outdated = place.as_ref().is_some_and(|place| place.outdated.is_some());
        let original = place.and_then(|place| place.original);
        agent::AskThread {
            origin: external.map_or_else(
                || "a thread of this review (local draft comments, not published)".to_owned(),
                |external| format!("a thread imported from {}", external.provider_id),
            ),
            id: thread_id.to_owned(),
            resolved: first.resolved_at_ms.is_some(),
            outdated,
            written_on: original.as_ref().map(|original| agent::WrittenOn {
                path: original.path.clone(),
                lines: original.lines.map(|(_, start, end)| (start, end)),
                old_side: original
                    .lines
                    .is_some_and(|(side, ..)| side == ReviewLineSide::Old),
                commit: first.anchor.head_oid.clone(),
            }),
            shown_at,
            comments: comments
                .iter()
                .map(|comment| agent::AskComment {
                    author: external
                        .and_then(|external| external.authors.get(&comment.comment_id))
                        .cloned()
                        .unwrap_or_else(|| "the reviewer (draft)".to_owned()),
                    body: comment.body.clone(),
                })
                .collect(),
            diff_hunk: original.filter(|_| outdated).map(|original| {
                original
                    .text
                    .iter()
                    .map(bcode_code_review::follow::marked_line)
                    .collect::<Vec<_>>()
                    .join("\n")
            }),
            url: external.and_then(|external| external.url.clone()),
        }
    }

    /// Diff lines of a line anchor, `+`/`-`/` ` prefixed (bounded).
    pub(super) fn anchor_lines(&self, anchor: &DocAnchor) -> Vec<String> {
        let (Some(review), Some(file), AnchorTarget::Lines(lines)) =
            (self.review.as_ref(), anchor.file.as_ref(), &anchor.target)
        else {
            return Vec::new();
        };
        let within = |range: Option<(u32, u32)>, line: Option<u32>| matches!((range, line), (Some((start, end)), Some(line)) if (start..=end).contains(&line));
        let Some(start) = review.doc.index_of(&ItemKey::FileHeader(file.clone())) else {
            return Vec::new();
        };
        let marker = |kind: LineKind| match kind {
            LineKind::Added => '+',
            LineKind::Removed => '-',
            _ => ' ',
        };
        let mut out = Vec::new();
        // Side-by-side rows pair removed with added lines; the added ones are held back until
        // the change ends so the lines read in unified order whichever layout is shown.
        let mut added = Vec::new();
        for index in start..start.saturating_add(20_000) {
            let Some(item) = review.doc.item(index) else {
                break;
            };
            if item.file() != Some(file) {
                break;
            }
            match item {
                ReviewItem::Line(line)
                    if within(lines.old, line.old_line) || within(lines.new, line.new_line) =>
                {
                    out.append(&mut added);
                    out.push(format!(
                        "{}{}",
                        marker(line.kind),
                        line.content.text().unwrap_or_default()
                    ));
                }
                ReviewItem::LinePair(pair) => {
                    let old = pair
                        .old
                        .as_ref()
                        .filter(|side| within(lines.old, Some(side.line)));
                    let new = pair
                        .new
                        .as_ref()
                        .filter(|side| within(lines.new, Some(side.line)));
                    let changed = |side: Option<&PairSide>| {
                        side.is_some_and(|side| side.kind != LineKind::Context)
                    };
                    if !changed(pair.old.as_ref()) && !changed(pair.new.as_ref()) {
                        if let Some(side) = old.or(new) {
                            out.append(&mut added);
                            out.push(format!(" {}", side.content.text().unwrap_or_default()));
                        }
                    } else {
                        if let Some(side) = old {
                            out.push(format!(
                                "{}{}",
                                marker(side.kind),
                                side.content.text().unwrap_or_default()
                            ));
                        }
                        if let Some(side) = new {
                            added.push(format!(
                                "{}{}",
                                marker(side.kind),
                                side.content.text().unwrap_or_default()
                            ));
                        }
                    }
                }
                _ => {}
            }
            if out.len() >= agent::MAX_PROMPT_LINES {
                break;
            }
        }
        out.append(&mut added);
        out.truncate(agent::MAX_PROMPT_LINES);
        out
    }

    /// Open a linked session, remembering the exact position to restore on return.
    pub(super) fn open_session(&mut self, session: &str) -> Option<Action> {
        let Ok(session_id) = session.parse::<bcode_session_models::SessionId>() else {
            self.set_status("could not open linked session", StatusSeverity::Error);
            return None;
        };
        if let Some(review) = &self.review {
            self.return_to = Some((review.cursor.clone(), review.list.borrow().position()));
        }
        Some(Action::OpenSession { session_id })
    }

    /// Restore the position remembered when a linked session opened.
    pub(super) fn restore_return(&mut self) {
        let Some((cursor, position)) = self.return_to.take() else {
            return;
        };
        let Some(review) = self.review.as_mut() else {
            return;
        };
        review.list.borrow_mut().set_position(position);
        if let Some(cursor) = cursor
            && let Some(index) = review.doc.index_of(&cursor)
        {
            review.cursor_index = index;
            review.cursor = Some(cursor);
        }
        self.set_status("returned from linked Bcode session", StatusSeverity::Info);
    }

    pub(super) fn persisted_anchor(
        &self,
        anchor: &DocAnchor,
    ) -> bcode_code_review_models::DraftAnchor {
        self.review.as_ref().map_or_else(
            || anchor.to_draft_anchor(),
            |review| review.doc.draft_anchor(anchor),
        )
    }

    /// The document anchor of a persisted anchor (at its file in this review).
    ///
    /// An anchor of a series group (its own, or the group a legacy anchor without one
    /// belongs to, see [`ReviewDocument::anchor_group`]) only ever lands in that group. Any
    /// other anchor lands on the path in its source, wherever that source shows it.
    ///
    /// [`ReviewDocument::anchor_group`]: bcode_code_review::document::ReviewDocument::anchor_group
    pub(super) fn doc_anchor(&self, anchor: &bcode_code_review_models::DraftAnchor) -> DocAnchor {
        let file = self.review.as_ref().and_then(|review| {
            if anchor.kind == ReviewAnchorKind::Review {
                return None;
            }
            let group = review.doc.anchor_group(anchor);
            // A series anchor that names no member of it has no group to land in.
            if group.is_none()
                && anchor
                    .source_id
                    .as_ref()
                    .is_some_and(|id| self.commit_series.contains_key(id))
            {
                return None;
            }
            review
                .doc
                .file_keys()
                .filter(|file| file.path == anchor.file_path)
                .find(|file| {
                    group.as_ref().map_or_else(
                        || {
                            anchor
                                .source_id
                                .as_deref()
                                .is_none_or(|id| id == file.source_id)
                        },
                        |group| {
                            review
                                .doc
                                .group_of_key(&ItemKey::FileHeader((*file).clone()))
                                == Some(group)
                        },
                    )
                })
                .cloned()
        });
        DocAnchor {
            file,
            target: bcode_code_review::document::target_of(anchor),
            head_oid: anchor.head_oid.clone(),
            blob_oid: anchor.blob_oid.clone(),
            other_blob_oid: anchor.other_blob_oid.clone(),
        }
    }

    /// The document anchor of the thread or AI answer `key`, made at `anchor`: at its lines
    /// now, or on its file when they have no place, so nothing is composed or asked about
    /// whatever lines have the old numbers.
    pub(super) fn anchor_now(
        &self,
        key: &ItemKey,
        anchor: &bcode_code_review_models::DraftAnchor,
    ) -> DocAnchor {
        let place = self
            .review
            .as_ref()
            .and_then(|review| review.doc.place_of(key));
        match place {
            Some(place) if place.outdated.is_some() || place.following || place.unknown => {
                DocAnchor {
                    target: AnchorTarget::File,
                    blob_oid: None,
                    other_blob_oid: None,
                    ..self.doc_anchor(&place.anchor)
                }
            }
            Some(place) => self.doc_anchor(&place.anchor),
            None => self.doc_anchor(anchor),
        }
    }

    /// `path:line` of the thread `thread_id`, made at `anchor`, where it is now; an outdated
    /// one, and one whose place is not known, says so.
    pub(super) fn thread_place(
        &self,
        thread_id: &str,
        anchor: &bcode_code_review_models::DraftAnchor,
    ) -> String {
        let place = self.review.as_ref().and_then(|review| {
            review.doc.place_of(&ItemKey::Thread {
                thread_id: thread_id.to_owned(),
            })
        });
        place.map_or_else(
            || location_label(anchor),
            |place| {
                let label = location_label(&place.anchor);
                if place.outdated.is_some() {
                    format!("{label} (outdated)")
                } else if place.unknown {
                    format!("{label} ({UNKNOWN_PLACE})")
                } else {
                    label
                }
            },
        )
    }

    // ----------------------------------------------------------------------------------------
    // Threads panel
    // ----------------------------------------------------------------------------------------

    /// Rebuild the threads panel rows when annotations or the filter changed.
    pub(super) fn sync_thread_rows(&self) {
        let Some(review) = &self.review else {
            return;
        };
        let stamp = self
            .notes
            .revision()
            .wrapping_mul(16)
            .wrapping_add(self.threads_filter as u64)
            ^ self.folds.revision.rotate_left(29);
        let mut rows = review.threads.borrow_mut();
        if rows.revision == Some(stamp) {
            return;
        }
        *rows = ThreadRows {
            revision: Some(stamp),
            ..ThreadRows::default()
        };
        let theme = &self.theme;
        let places = review.doc.places();
        let mut entries: Vec<(String, u32, ItemKey, Line)> = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for draft in self.notes.drafts() {
            // A held reply is listed with its pull request thread.
            if draft.anchor.reply_to.is_some() || !seen.insert(draft.thread_id.clone()) {
                continue;
            }
            let comments = self.notes.thread(&draft.thread_id);
            let Some(first) = comments.first() else {
                continue;
            };
            if !self.threads_filter.matches_thread(first) || !self.listed(&first.thread_id) {
                continue;
            }
            let resolved = first.resolved_at_ms.is_some();
            let key = ItemKey::Thread {
                thread_id: first.thread_id.clone(),
            };
            let Some(row) = self.panel_place(&places, &key, &first.anchor) else {
                continue;
            };
            let body = first.body.lines().next().unwrap_or_default().to_owned();
            entries.push((
                row.path.clone(),
                row.line,
                key,
                Line::from_spans(row.spans(
                    vec![
                        self.viewed_mark(&first.thread_id),
                        Span::styled(theme.icons.thread, theme.thread),
                        Span::raw(" "),
                        if resolved {
                            Span::styled("resolved", theme.badge_resolved)
                        } else {
                            Span::styled("open", theme.badge_open)
                        },
                        Span::raw(" "),
                        Span::styled(notes::severity_label(first.severity), theme.muted),
                        Span::raw(" "),
                    ],
                    body,
                    theme,
                )),
            ));
        }
        entries.extend(self.external_thread_entries(&places));
        entries.extend(self.remote_thread_entries(&places));
        let listed: std::collections::BTreeSet<String> = entries
            .iter()
            .filter_map(|(_, _, key, _)| match key {
                ItemKey::Thread { thread_id } => Some(thread_id.clone()),
                _ => None,
            })
            .collect();
        let mut following = self.exchange_entries(&places, &listed, &mut entries);
        entries.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
        let entries = entries.into_iter().flat_map(|(_, _, key, row)| {
            let after = match &key {
                ItemKey::Thread { thread_id } => following.remove(thread_id).unwrap_or_default(),
                _ => Vec::new(),
            };
            std::iter::once((key, row)).chain(after)
        });
        for (index, (key, line)) in entries.take(1_024).enumerate() {
            rows.items
                .push(TreeViewItem::rich(format!("t{index}"), line, 0));
            rows.keys.push(key);
        }
    }

    /// Threads panel entries of AI questions: `(path, line, key, row)` pushed onto `entries`,
    /// except those asked from a thread in `listed`, returned by that thread to list right
    /// after it.
    fn exchange_entries(
        &self,
        places: &Places,
        listed: &std::collections::BTreeSet<String>,
        entries: &mut Vec<(String, u32, ItemKey, Line)>,
    ) -> std::collections::BTreeMap<String, Vec<(ItemKey, Line)>> {
        let theme = &self.theme;
        let mut following: std::collections::BTreeMap<String, Vec<(ItemKey, Line)>> =
            std::collections::BTreeMap::new();
        for exchange in self.notes.exchanges() {
            let anchor = self.notes.exchange_anchor(exchange);
            if !self.threads_filter.matches_exchange(exchange, anchor) {
                continue;
            }
            let key = ItemKey::AgentThread {
                id: exchange.exchange_id.clone(),
            };
            let Some(place) = self.panel_place(places, &key, anchor) else {
                continue;
            };
            let (path, line) = (place.path.clone(), place.line);
            let question = exchange.question.lines().next().unwrap_or_default();
            let row = Line::from_spans(place.spans(
                vec![Span::styled(theme.icons.ai, theme.badge_ai), Span::raw(" ")],
                question.to_owned(),
                theme,
            ));
            match self
                .notes
                .exchange_thread(exchange)
                .filter(|thread_id| listed.contains(*thread_id))
            {
                Some(thread_id) => following
                    .entry(thread_id.to_owned())
                    .or_default()
                    .push((key, row)),
                None => entries.push((path, line, key, row)),
            }
        }
        following
    }

    /// Where the threads panel lists the annotation `key`, made at `anchor`; `None` when the
    /// filter lists only outdated ones and it is not.
    fn panel_place(
        &self,
        places: &Places,
        key: &ItemKey,
        anchor: &bcode_code_review_models::DraftAnchor,
    ) -> Option<PanelPlace> {
        let place = places.get(key);
        let outdated = place.is_some_and(|place| place.outdated.is_some());
        if self.threads_filter == super::find::ThreadsFilter::Outdated && !outdated {
            return None;
        }
        let was = place
            .filter(|_| outdated)
            .and_then(|place| place.original.as_ref()?.text.first())
            .map(|line| line.text.trim().to_owned());
        let anchor = place.map_or(anchor, |place| &place.anchor);
        Some(PanelPlace {
            path: anchor.file_path.clone(),
            line: anchor.new_line.or(anchor.old_line).unwrap_or(0),
            label: location_label(anchor),
            outdated,
            unknown: place.is_some_and(|place| place.unknown),
            was,
        })
    }

    /// Whether the threads filter lists `thread_id` by its viewed state.
    fn listed(&self, thread_id: &str) -> bool {
        self.threads_filter != super::find::ThreadsFilter::Unviewed
            || !self.thread_viewed(thread_id).is_viewed()
    }

    /// A threads panel row's viewed mark: `✓ `, `○ `, or `• N ` when comments came since.
    fn viewed_mark(&self, thread_id: &str) -> Span {
        let theme = &self.theme;
        let viewed = self.thread_viewed(thread_id);
        match viewed.new_count() {
            0 if viewed.is_viewed() => {
                Span::styled(format!("{} ", theme.icons.viewed), theme.viewed)
            }
            0 => Span::styled(format!("{} ", theme.icons.unviewed), theme.muted),
            new => Span::styled(format!("{} {new} ", theme.icons.new), theme.badge_draft),
        }
    }

    /// Threads panel entries of pull request threads: `(path, line, key, row)`.
    fn remote_thread_entries(&self, places: &Places) -> Vec<(String, u32, ItemKey, Line)> {
        let theme = &self.theme;
        let mut entries = Vec::new();
        for (thread_id, remote) in self.notes.remote_threads() {
            if !self.threads_filter.matches_remote(remote) || !self.listed(thread_id) {
                continue;
            }
            let comments = self.notes.thread(thread_id);
            let Some(first) = comments.first() else {
                continue;
            };
            let author = remote
                .authors
                .get(&first.comment_id)
                .map_or_default(|(author, _)| author.clone());
            let (state, style) = if remote.resolved {
                ("resolved", theme.badge_resolved)
            } else if remote.waiting {
                ("waiting on you", theme.pill_warning)
            } else if remote.new {
                ("new", theme.badge_draft)
            } else {
                ("open", theme.badge_open)
            };
            let key = ItemKey::Thread {
                thread_id: thread_id.clone(),
            };
            let Some(row) = self.panel_place(places, &key, &first.anchor) else {
                continue;
            };
            let latest = comments
                .last()
                .map_or_default(|last| last.body.lines().next().unwrap_or_default().to_owned());
            entries.push((
                row.path.clone(),
                row.line,
                key,
                Line::from_spans(row.spans(
                    vec![
                        self.viewed_mark(thread_id),
                        Span::styled(theme.icons.thread, theme.thread),
                        Span::raw(" "),
                        Span::styled(state, style),
                        Span::raw(" "),
                        Span::styled(author, theme.title),
                        Span::raw(" "),
                    ],
                    latest,
                    theme,
                )),
            ));
        }
        entries
    }

    /// Threads panel entries of imported threads: `(path, line, key, row)`.
    fn external_thread_entries(&self, places: &Places) -> Vec<(String, u32, ItemKey, Line)> {
        let theme = &self.theme;
        let mut entries = Vec::new();
        let mut seen_external = std::collections::BTreeSet::new();
        for draft in self.notes.external_drafts() {
            if !seen_external.insert(draft.thread_id.clone())
                || !self.threads_filter.matches_thread(draft)
                || !self.listed(&draft.thread_id)
            {
                continue;
            }
            let Some(external) = self.notes.external(&draft.thread_id) else {
                continue;
            };
            let key = ItemKey::Thread {
                thread_id: draft.thread_id.clone(),
            };
            let Some(row) = self.panel_place(places, &key, &draft.anchor) else {
                continue;
            };
            let body = draft.body.lines().next().unwrap_or_default().to_owned();
            entries.push((
                row.path.clone(),
                row.line,
                key,
                Line::from_spans(row.spans(
                    vec![
                        self.viewed_mark(&draft.thread_id),
                        Span::styled(theme.icons.thread, theme.thread),
                        Span::raw(" "),
                        Span::styled("imported", theme.badge_ai),
                        Span::raw(" "),
                        Span::styled(external.provider_id.clone(), theme.muted),
                        Span::raw(" "),
                    ],
                    body,
                    theme,
                )),
            ));
        }
        entries
    }
}

/// Where every annotation of the document is now.
type Places = std::collections::BTreeMap<ItemKey, bcode_code_review::document::AnchorPlace>;

/// Where a threads panel row's annotation is.
struct PanelPlace {
    path: String,
    line: u32,
    label: String,
    outdated: bool,
    unknown: bool,
    /// The first commented line as it was, for an outdated one.
    was: Option<String>,
}

impl PanelPlace {
    /// `lead`, the place, and `text`; an outdated annotation says so and what it was on.
    fn spans(&self, mut lead: Vec<Span>, text: String, theme: &ReviewTheme) -> Vec<Span> {
        lead.push(Span::styled(self.label.clone(), theme.path));
        lead.push(Span::raw(" "));
        if self.outdated {
            lead.push(Span::styled("outdated", theme.badge_outdated));
            lead.push(Span::raw(" "));
        }
        if self.unknown {
            lead.push(Span::styled(UNKNOWN_PLACE, theme.pill_warning));
            lead.push(Span::raw(" "));
        }
        lead.push(Span::styled(text, theme.text));
        if let Some(was) = self.was.as_deref().filter(|was| !was.is_empty()) {
            lead.push(Span::styled(format!(" · was: {was}"), theme.muted));
        }
        lead
    }
}

/// Move the cursor to an annotation; one in a file whose content is not resident moves to the
/// file's header and finishes once the file loads.
pub(super) fn jump_to_annotation(review: &mut Review, key: &ItemKey) {
    // A card behind its line's comment marker shows under the line first.
    if review.doc.reveal(key) {
        review.revealed.push(key.clone());
        review.note_splices();
    }
    // An annotation in a folded file opens it.
    if let Some(file) = review.doc.jump_to(key).and_then(|target| target.opens) {
        review.doc.set_collapsed(&file, false);
        review.note_splices();
    }
    match review.doc.jump_to(key) {
        Some(target) => {
            review.set_cursor(target.index, AnchorPolicy::Center);
            review.pending_jump = target.needs_load.map(|_| key.clone());
        }
        None => review.pending_jump = None,
    }
}

/// The line key an anchor's composer returns to.
fn anchor_key(
    doc: &bcode_code_review::document::ReviewDocument,
    anchor: &DocAnchor,
) -> Option<ItemKey> {
    let file = anchor.file.clone()?;
    match &anchor.target {
        AnchorTarget::Lines(lines) => doc.map_key(&ItemKey::Line {
            file,
            side: lines.end_side,
            line: lines.end_line(),
        }),
        _ => Some(ItemKey::FileHeader(file)),
    }
}

const fn anchor_range(anchor: &DocAnchor, side: ReviewLineSide) -> Option<(u32, u32)> {
    match &anchor.target {
        AnchorTarget::Lines(lines) => match side {
            ReviewLineSide::Old => lines.old,
            ReviewLineSide::New => lines.new,
        },
        _ => None,
    }
}

pub(super) fn location_label(anchor: &bcode_code_review_models::DraftAnchor) -> String {
    if anchor.kind == ReviewAnchorKind::Review {
        return "review".to_owned();
    }
    anchor.new_line.or(anchor.old_line).map_or_else(
        || anchor.file_path.clone(),
        |line| format!("{}:{line}", anchor.file_path),
    )
}
