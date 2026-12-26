//! Review annotations: drafts, threads, AI exchanges, and suggestions, kept in the review
//! store (`draft.*`, `thread.*`, `review.ai_exchange*`,
//! `suggestions-list`).
//!
//! * Changes are optimistic: the store changes at once, and the matching service call is queued.
//!   Calls run one at a time in order; each completion is reconciled by its job identity (never
//!   by body or position), and a failed call rolls its own change back.
//! * A new draft has a local id until its save completes; local drafts cannot be edited or
//!   deleted yet (the service does not know them).
//! * Requests use the annotation scope stored reviews have always used for their workspace, so
//!   older reviews keep their threads.

use bcode_code_review::document::Annotations;
use bcode_code_review_models::{
    ClassifyThreadRequest, ClassifyThreadResponse, DeleteDraftRequest,
    DeleteReviewAiExchangeRequest, DraftAnchor, DraftComment, ExternalAnchorMappingStatus,
    ExternalReviewImportRecord, ExternalReviewThreadState, ListDraftsRequest, ListDraftsResponse,
    ListExternalReviewImportsRequest, ListExternalReviewImportsResponse, ListPublishRecordsRequest,
    ListPublishRecordsResponse, ListReviewAiExchangesRequest, ListReviewAiExchangesResponse,
    ListReviewSuggestionsRequest, ListReviewSuggestionsResponse, ResolveThreadRequest,
    ReviewAiExchange, ReviewAiExchangeStatus, ReviewContentPinRequest, ReviewContentPinResponse,
    ReviewPublishRecord, ReviewScope, ReviewSuggestion, ReviewTarget, ReviewThreadKind,
    ReviewThreadSeverity, ReviewWorkspace, SaveDraftRequest, SaveDraftResponse,
    SavePublishRecordRequest, SaveReviewSuggestionRequest, UpdateDraftRequest,
};
use std::collections::VecDeque;
use std::path::PathBuf;

use crate::services::ReviewServices;

/// `draft.list`.
pub const OP_DRAFT_LIST: &str = "draft.list";
/// `draft.save`.
pub const OP_DRAFT_SAVE: &str = "draft.save";
/// `draft.update`.
pub const OP_DRAFT_UPDATE: &str = "draft.update";
/// `draft.delete`.
pub const OP_DRAFT_DELETE: &str = "draft.delete";
/// `thread.resolve`.
pub const OP_THREAD_RESOLVE: &str = "thread.resolve";
/// `thread.link_session`.
pub const OP_THREAD_LINK_SESSION: &str = "thread.link_session";
/// Prefix of comment ids not persisted yet.
const LOCAL_PREFIX: &str = "local-";

/// Where annotation requests are addressed: the repository, the workspace's fallback target, and
/// its scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteScope {
    /// Repository path.
    pub repo_path: PathBuf,
    /// Fallback target.
    pub target: ReviewTarget,
    /// Workspace scope.
    pub scope: Option<ReviewScope>,
}

impl NoteScope {
    /// The scope of `workspace`: its annotation scope id ([`bcode_code_review::scope`]: the
    /// workspace id, or a per-target id for a transient review) with the first included
    /// source's target (the repository when it has none expressible as a target), the scope
    /// stored durable workspaces have always used.
    #[must_use]
    pub fn for_workspace(workspace: &ReviewWorkspace) -> Self {
        let (target, scope) = bcode_code_review::scope::annotation_scope(workspace);
        Self {
            repo_path: std::path::PathBuf::from(&workspace.repo_root),
            target,
            scope: Some(scope),
        }
    }
}

/// Every persisted annotation of a review.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoadedNotes {
    /// Drafts.
    pub drafts: Vec<DraftComment>,
    /// AI exchanges.
    pub exchanges: Vec<ReviewAiExchange>,
    /// Suggestions.
    pub suggestions: Vec<ReviewSuggestion>,
    /// External review snapshots (durable reviews).
    pub external: Vec<ExternalReviewImportRecord>,
    /// Publish records.
    pub published: Vec<ReviewPublishRecord>,
}

/// What an imported (external, read-only) thread carries besides its comments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalThread {
    /// Importer that produced it.
    pub importer_id: String,
    /// Provider of the thread.
    pub provider_id: String,
    /// Remote state.
    pub state: ExternalReviewThreadState,
    /// How its anchor mapped onto this review.
    pub mapping: ExternalAnchorMappingStatus,
    /// Mapping explanation.
    pub message: Option<String>,
    /// Browser URL.
    pub url: Option<String>,
    /// Author label per comment id.
    pub authors: std::collections::BTreeMap<String, String>,
}

/// Prefix of imported thread and comment ids.
pub const EXTERNAL_PREFIX: &str = "external:";

/// Prefix of the ids of pull request threads the review reads from their provider (followed by
/// the pull request's key, a `\u{1}`, and the provider's thread id).
pub const REMOTE_PREFIX: &str = "remote:";

/// The review's id of `thread_id` on the pull request `pull` (a [`crate::conversation::PullKey`]
/// id).
#[must_use]
pub fn remote_thread_id(pull: &str, thread_id: &str) -> String {
    format!("{REMOTE_PREFIX}{}", reply_target(pull, thread_id))
}

/// What a held reply's anchor names as the thread it replies to (`DraftAnchor::reply_to`).
#[must_use]
pub fn reply_target(pull: &str, thread_id: &str) -> String {
    format!("{pull}\u{1}{thread_id}")
}

/// The review's id of the pull request thread a held reply's `reply_to` names.
#[must_use]
pub fn replied_thread(reply_to: &str) -> String {
    format!("{REMOTE_PREFIX}{reply_to}")
}

/// A pull request thread as the review shows it, besides its comments.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct RemoteThreadInfo {
    /// The pull request ([`crate::conversation::PullKey`] id).
    pub pull: String,
    /// Provider's display name.
    pub provider_label: String,
    /// The provider's thread id.
    pub remote_id: String,
    /// Resolved.
    pub resolved: bool,
    /// The forge considers its code changed since.
    pub outdated: bool,
    /// How it was placed on the review.
    pub placement: bcode_code_review::conversation::Placement,
    /// The viewer may reply.
    pub can_reply: bool,
    /// The viewer may resolve or reopen it.
    pub can_resolve: bool,
    /// Someone else spoke last on something the viewer is part of.
    pub waiting: bool,
    /// Something in it arrived since the viewer last looked.
    pub new: bool,
    /// Web page.
    pub url: Option<String>,
    /// Author and time per comment id.
    pub authors: std::collections::BTreeMap<String, (String, Option<u64>)>,
    /// Comments the viewer wrote, by id.
    pub mine: std::collections::BTreeSet<String>,
    /// Provider repository.
    pub repository: String,
    /// Pull request number.
    pub number: u64,
    /// The thread as the forge reported it (where it was written, its comments and diff hunk).
    pub thread: bcode_code_review_models::RemoteThread,
}

impl RemoteThreadInfo {
    /// The id the review tools and the assistant use for this thread
    /// ([`bcode_code_review_models::pull_thread_ref`]): `<repository>#<number>:<thread id>`.
    #[must_use]
    pub fn tool_id(&self) -> String {
        bcode_code_review_models::pull_thread_ref(&self.repository, self.number, &self.remote_id)
    }
}

/// One remote thread to show: its info and comments (already anchored).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteNote {
    /// The review's thread id ([`remote_thread_id`]).
    pub thread_id: String,
    /// Where it shows.
    pub anchor: DraftAnchor,
    /// Its info.
    pub info: RemoteThreadInfo,
    /// Comments: id, body, created.
    pub comments: Vec<(String, String, u64)>,
}

/// One queued service call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mutation {
    /// Save a new draft (a new thread, or a reply when a thread with this `anchor` exists).
    Save {
        /// Local comment id until the save completes.
        local: String,
        /// The thread a reply joins; none for a new thread.
        thread: Option<String>,
        /// Anchor.
        anchor: DraftAnchor,
        /// Body.
        body: String,
        /// Kind and severity to give a new thread.
        classify: Option<(ReviewThreadKind, ReviewThreadSeverity)>,
        /// Working-tree content to keep first, so the comment can be followed.
        pin: Option<ReviewContentPinRequest>,
    },
    /// Replace a draft's body.
    Update {
        /// Comment id.
        comment_id: String,
        /// New body.
        body: String,
        /// Body before the change, restored on failure.
        previous: String,
    },
    /// Delete a draft.
    Delete {
        /// The deleted draft, restored on failure.
        comment: DraftComment,
        /// Its position, for restoring.
        index: usize,
    },
    /// Resolve or reopen a thread.
    Resolve {
        /// Thread id.
        thread_id: String,
        /// Thread anchor.
        anchor: DraftAnchor,
        /// Resolve (or reopen).
        resolved: bool,
        /// Resolution times before the change, per comment id.
        previous: Vec<(String, Option<u64>)>,
    },
    /// Set a thread's kind and severity.
    Classify {
        /// Thread id.
        thread_id: String,
        /// Thread anchor.
        anchor: DraftAnchor,
        /// Kind.
        kind: ReviewThreadKind,
        /// Severity.
        severity: ReviewThreadSeverity,
        /// Kind and severity before the change.
        previous: (ReviewThreadKind, ReviewThreadSeverity),
    },
    /// Delete an AI exchange.
    DeleteExchange {
        /// The deleted exchange, restored on failure.
        exchange: ReviewAiExchange,
    },
    /// Save an AI exchange again (the thread it was asked from, once known).
    SaveExchange {
        /// The exchange as saved.
        exchange: Box<ReviewAiExchange>,
    },
    /// Create or update a suggestion.
    SaveSuggestion {
        /// The suggestion as saved.
        suggestion: Box<ReviewSuggestion>,
        /// The suggestion before the change (`None` when it is new), restored on failure.
        previous: Option<Box<ReviewSuggestion>>,
    },
}

/// Result of one finished mutation.
#[derive(Debug)]
pub enum MutationResult {
    /// The saved draft.
    Saved(Box<DraftComment>),
    /// Done without a payload the store needs.
    Done,
    /// The call failed.
    Failed(String),
}

/// The threads of one publish record.
#[derive(Debug)]
struct Published {
    /// Their ids; empty in a record made before ids were kept.
    thread_ids: std::collections::BTreeSet<String>,
    /// Their anchors, as the comments were made.
    anchors: Vec<DraftAnchor>,
    /// When.
    at_ms: u64,
    /// Whether they were sent to where others read them, and not written to a file.
    sent: bool,
}

impl Published {
    /// Whether the thread with the first comment `first` is one of them. One started later is
    /// not, even at the same place.
    fn contains(&self, first: &DraftComment) -> bool {
        first.created_at_ms <= self.at_ms
            && if self.thread_ids.is_empty() {
                self.anchors
                    .iter()
                    .any(|anchor| anchor.same_place(&first.anchor))
            } else {
                self.thread_ids.contains(&first.thread_id)
            }
    }
}

/// The annotations of the open review and the mutations not yet persisted.
#[derive(Debug, Default)]
pub struct ReviewNotes {
    drafts: Vec<DraftComment>,
    /// Imported threads as read-only comments (never persisted as drafts).
    external_drafts: Vec<DraftComment>,
    external: std::collections::BTreeMap<String, ExternalThread>,
    external_records: Vec<ExternalReviewImportRecord>,
    /// Pull request threads read from their providers (never persisted).
    remote_drafts: Vec<DraftComment>,
    remote: std::collections::BTreeMap<String, RemoteThreadInfo>,
    /// What was published, by the records of it.
    published: Vec<Published>,
    /// Threads sent while the review is open, whether or not a record of it was saved, and when.
    sent_threads: std::collections::BTreeMap<String, u64>,
    exchanges: Vec<ReviewAiExchange>,
    suggestions: Vec<ReviewSuggestion>,
    queue: VecDeque<Mutation>,
    running: Option<Mutation>,
    next_local: u64,
    revision: u64,
    /// Threads of the drafts saved lately, by the local id they were added under.
    saved_threads: std::collections::BTreeMap<String, String>,
    /// Persisted ids of threads saved lately, by their local thread id.
    renamed_threads: std::collections::BTreeMap<String, String>,
}

/// Saved drafts whose threads are remembered by local id.
const MAX_SAVED_THREADS: usize = 64;

impl ReviewNotes {
    /// Changes whenever any annotation changed (rows showing annotations key on it).
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    const fn touch(&mut self) {
        self.revision += 1;
    }

    /// Replace the persisted annotations, keeping drafts whose save has not completed.
    pub fn load(&mut self, loaded: LoadedNotes) {
        let local: Vec<DraftComment> = self
            .drafts
            .iter()
            .filter(|draft| is_local(&draft.comment_id))
            .cloned()
            .collect();
        // Drafts whose deletion is still queued or running stay deleted.
        let deleting: std::collections::BTreeSet<String> = self
            .queue
            .iter()
            .chain(self.running.iter())
            .filter_map(|mutation| match mutation {
                Mutation::Delete { comment, .. } => Some(comment.comment_id.clone()),
                _ => None,
            })
            .collect();
        self.drafts = loaded.drafts;
        self.drafts
            .retain(|draft| !deleting.contains(&draft.comment_id));
        self.drafts.extend(local);
        self.exchanges = loaded.exchanges;
        self.suggestions = loaded.suggestions;
        self.set_external(loaded.external);
        self.set_published(&loaded.published);
        self.touch();
    }

    /// Replace the imported threads with these snapshots (one per importer).
    pub fn set_external(&mut self, records: Vec<ExternalReviewImportRecord>) {
        self.external_drafts.clear();
        self.external.clear();
        for record in &records {
            for thread in &record.threads {
                let thread_id = format!(
                    "{EXTERNAL_PREFIX}{}:{}",
                    record.importer_id, thread.identity.external_id
                );
                let anchor = thread
                    .mapping
                    .anchor
                    .clone()
                    .filter(|_| thread.mapping.status != ExternalAnchorMappingStatus::Unmappable)
                    .unwrap_or_else(review_anchor);
                let resolved = thread.state == ExternalReviewThreadState::Resolved;
                let mut authors = std::collections::BTreeMap::new();
                for (index, comment) in thread.comments.iter().enumerate() {
                    let comment_id = format!("{thread_id}:{}", comment.identity.external_id);
                    if let Some(author) = &comment.author_label {
                        authors.insert(comment_id.clone(), author.clone());
                    }
                    let created = comment
                        .created_at_ms
                        .unwrap_or_else(|| u64::try_from(index).unwrap_or(u64::MAX));
                    self.external_drafts.push(DraftComment {
                        comment_id,
                        thread_id: thread_id.clone(),
                        anchor: anchor.clone(),
                        body: comment.body.clone(),
                        created_at_ms: created,
                        updated_at_ms: comment.updated_at_ms.unwrap_or(created),
                        session_id: None,
                        resolved_at_ms: resolved.then_some(created),
                        thread_kind: ReviewThreadKind::Note,
                        severity: ReviewThreadSeverity::Info,
                    });
                }
                self.external.insert(
                    thread_id,
                    ExternalThread {
                        importer_id: record.importer_id.clone(),
                        provider_id: thread.identity.provider_id.clone(),
                        state: thread.state,
                        mapping: thread.mapping.status,
                        message: thread.mapping.message.clone(),
                        url: thread.identity.url.clone(),
                        authors,
                    },
                );
            }
        }
        self.external_records = records;
        self.touch();
    }

    /// Add (or replace) one importer's snapshot.
    pub fn put_external(&mut self, record: ExternalReviewImportRecord) {
        let mut records = std::mem::take(&mut self.external_records);
        records.retain(|existing| existing.importer_id != record.importer_id);
        records.push(record);
        self.set_external(records);
    }

    /// Replace the pull request threads read from providers with `notes`. Returns whether
    /// anything shown changed.
    pub fn set_remote(&mut self, notes: Vec<RemoteNote>) -> bool {
        let mut drafts = Vec::new();
        let mut remote = std::collections::BTreeMap::new();
        for note in notes {
            for (comment_id, body, created) in note.comments {
                drafts.push(DraftComment {
                    comment_id,
                    thread_id: note.thread_id.clone(),
                    anchor: note.anchor.clone(),
                    body,
                    created_at_ms: created,
                    updated_at_ms: created,
                    session_id: None,
                    resolved_at_ms: note.info.resolved.then_some(created),
                    thread_kind: ReviewThreadKind::Note,
                    severity: ReviewThreadSeverity::Info,
                });
            }
            remote.insert(note.thread_id, note.info);
        }
        if drafts == self.remote_drafts && remote == self.remote {
            return false;
        }
        self.remote_drafts = drafts;
        self.remote = remote;
        self.touch();
        true
    }

    /// The pull request thread `thread_id`, when it is one.
    #[must_use]
    pub fn remote(&self, thread_id: &str) -> Option<&RemoteThreadInfo> {
        self.remote.get(thread_id)
    }

    /// Every pull request thread shown, by id.
    #[must_use]
    pub const fn remote_threads(&self) -> &std::collections::BTreeMap<String, RemoteThreadInfo> {
        &self.remote
    }

    /// The id the review tools (`code_review.*`), the app's tools and the assistant's context
    /// use for the thread the review knows as `thread_id`.
    ///
    /// The review keys a pull request thread by its provider and pull request
    /// ([`remote_thread_id`]); the tools name it by repository, number and thread
    /// ([`RemoteThreadInfo::tool_id`]). Local and imported threads have one id for both.
    /// [`Self::thread_for_tool_id`] maps the other way.
    #[must_use]
    pub fn tool_thread_id(&self, thread_id: &str) -> String {
        self.remote
            .get(thread_id)
            .map_or_else(|| thread_id.to_owned(), RemoteThreadInfo::tool_id)
    }

    /// The review's own id of the thread a tool names `id` ([`Self::tool_thread_id`]; the
    /// review's own id is taken too). `None` when no thread the review holds has it.
    #[must_use]
    pub fn thread_for_tool_id(&self, id: &str) -> Option<String> {
        let id = id.trim();
        if id.is_empty() {
            return None;
        }
        if self.remote.contains_key(id) {
            return Some(id.to_owned());
        }
        if bcode_code_review_models::is_pull_thread_ref(id) {
            return self
                .remote
                .iter()
                .find(|(_, info)| info.tool_id() == id)
                .map(|(thread_id, _)| thread_id.clone());
        }
        self.thread_ids().contains(id).then(|| id.to_owned())
    }

    /// Mark the pull request thread `thread_id` resolved or open at once (until the next read).
    pub fn set_remote_resolved(&mut self, thread_id: &str, resolved: bool) {
        if let Some(info) = self.remote.get_mut(thread_id) {
            info.resolved = resolved;
            for draft in &mut self.remote_drafts {
                if draft.thread_id == thread_id {
                    draft.resolved_at_ms = resolved.then_some(draft.created_at_ms);
                }
            }
            self.touch();
        }
    }

    /// Drafts held as replies to pull request threads (sent with the next review).
    #[must_use]
    pub fn held_replies(&self) -> Vec<&DraftComment> {
        self.drafts
            .iter()
            .filter(|draft| draft.anchor.reply_to.is_some())
            .collect()
    }

    /// The imported thread `thread_id`, when it is one.
    #[must_use]
    pub fn external(&self, thread_id: &str) -> Option<&ExternalThread> {
        self.external.get(thread_id)
    }

    /// Imported comments.
    #[must_use]
    pub fn external_drafts(&self) -> &[DraftComment] {
        &self.external_drafts
    }

    /// Imported threads.
    #[must_use]
    pub fn external_count(&self) -> usize {
        self.external.len()
    }

    /// Replace what is known to be published with `records` (submitted ones).
    pub fn set_published(&mut self, records: &[ReviewPublishRecord]) {
        let exporters: Vec<String> = bcode_code_review::store::publishers()
            .into_iter()
            .map(|manifest| manifest.id)
            .collect();
        self.published = records
            .iter()
            .filter(|record| record.submitted)
            .map(|record| Published {
                thread_ids: record.published_thread_ids.iter().cloned().collect(),
                anchors: record.published_thread_anchors.clone(),
                at_ms: record.created_at_ms,
                sent: !exporters.contains(&record.publisher_id),
            })
            .collect();
        self.touch();
    }

    /// Remember that `threads` were sent at `at_ms`.
    pub fn note_sent(&mut self, threads: impl IntoIterator<Item = String>, at_ms: u64) {
        self.sent_threads
            .extend(threads.into_iter().map(|thread| (thread, at_ms)));
        self.touch();
    }

    /// The oldest comment of the local thread `thread_id`.
    fn first_comment(&self, thread_id: &str) -> Option<&DraftComment> {
        self.drafts
            .iter()
            .filter(|draft| draft.thread_id == thread_id)
            .min_by_key(|draft| draft.created_at_ms)
    }

    /// Whether the thread `thread_id` was sent to where others read it, so that publishing it
    /// again would post it twice. A thread written to a file was not, and neither was one started
    /// where another one had been sent before.
    #[must_use]
    pub fn is_sent(&self, thread_id: &str) -> bool {
        self.first_comment(thread_id).is_some_and(|first| {
            self.sent_threads
                .get(thread_id)
                .is_some_and(|at_ms| first.created_at_ms <= *at_ms)
                || self
                    .published
                    .iter()
                    .any(|published| published.sent && published.contains(first))
        })
    }

    /// Whether the thread `thread_id` was published, to a file or to where others read it.
    #[must_use]
    pub fn is_published(&self, thread_id: &str) -> bool {
        !self.published.is_empty()
            && self.first_comment(thread_id).is_some_and(|first| {
                self.published
                    .iter()
                    .any(|published| published.contains(first))
            })
    }

    /// The annotations as the document shows them (imported threads included).
    #[must_use]
    pub fn annotations(&self) -> Annotations {
        Annotations {
            drafts: self
                .drafts
                .iter()
                // A held reply shows in its pull request thread, not as a thread of its own.
                .filter(|draft| draft.anchor.reply_to.is_none())
                .chain(&self.external_drafts)
                .chain(&self.remote_drafts)
                .cloned()
                .collect(),
            exchanges: self.exchanges.clone(),
            suggestions: self.suggestions.clone(),
        }
    }

    /// A draft by comment id.
    #[must_use]
    pub fn comment(&self, comment_id: &str) -> Option<&DraftComment> {
        self.drafts
            .iter()
            .chain(&self.external_drafts)
            .chain(&self.remote_drafts)
            .find(|draft| draft.comment_id == comment_id)
    }

    /// Comments of a thread, oldest first.
    #[must_use]
    pub fn thread(&self, thread_id: &str) -> Vec<&DraftComment> {
        let mut comments: Vec<&DraftComment> = if thread_id.starts_with(EXTERNAL_PREFIX) {
            self.external_drafts
                .iter()
                .filter(|draft| draft.thread_id == thread_id)
                .collect()
        } else if thread_id.starts_with(REMOTE_PREFIX) {
            // Its comments, then the replies held for the next review.
            self.remote_drafts
                .iter()
                .filter(|draft| draft.thread_id == thread_id)
                .chain(self.drafts.iter().filter(|draft| {
                    draft
                        .anchor
                        .reply_to
                        .as_deref()
                        .is_some_and(|reply_to| replied_thread(reply_to) == thread_id)
                }))
                .collect()
        } else {
            self.drafts
                .iter()
                .filter(|draft| draft.thread_id == thread_id)
                .collect()
        };
        comments.sort_by(|a, b| {
            (a.created_at_ms, &a.comment_id).cmp(&(b.created_at_ms, &b.comment_id))
        });
        comments
    }

    /// Every thread shown, by id: drafts, imported and pull request threads.
    #[must_use]
    pub fn thread_ids(&self) -> std::collections::BTreeSet<String> {
        self.drafts
            .iter()
            .filter(|draft| draft.anchor.reply_to.is_none())
            .chain(&self.external_drafts)
            .chain(&self.remote_drafts)
            .map(|draft| draft.thread_id.clone())
            .collect()
    }

    /// A thread's comments as viewed state counts them: id, and whether the viewer wrote it
    /// (drafts and held replies are; imported comments are not).
    #[must_use]
    pub fn comment_refs(&self, thread_id: &str) -> Vec<(String, bool)> {
        let remote = self.remote.get(thread_id);
        let external = thread_id.starts_with(EXTERNAL_PREFIX);
        self.thread(thread_id)
            .into_iter()
            .map(|comment| {
                let id = &comment.comment_id;
                let mine = remote.map_or(!external, |info| {
                    info.mine.contains(id) || !id.starts_with(REMOTE_PREFIX)
                });
                (id.clone(), mine)
            })
            .collect()
    }

    /// Whether a thread is resolved: its forge's state, or every comment resolved.
    #[must_use]
    pub fn thread_resolved(&self, thread_id: &str) -> bool {
        if let Some(info) = self.remote.get(thread_id) {
            return info.resolved;
        }
        let comments = self.thread(thread_id);
        !comments.is_empty()
            && comments
                .iter()
                .all(|comment| comment.resolved_at_ms.is_some())
    }

    /// Every draft.
    #[must_use]
    pub fn drafts(&self) -> &[DraftComment] {
        &self.drafts
    }

    /// An AI exchange by id.
    #[must_use]
    pub fn exchange(&self, exchange_id: &str) -> Option<&ReviewAiExchange> {
        self.exchanges
            .iter()
            .find(|exchange| exchange.exchange_id == exchange_id)
    }

    /// Every AI exchange.
    #[must_use]
    pub fn exchanges(&self) -> &[ReviewAiExchange] {
        &self.exchanges
    }

    /// The id the thread `thread_id` goes by now: its persisted id when it was named by the
    /// local id it had before its save completed (lately), else `thread_id`.
    #[must_use]
    pub fn current_thread_id(&self, thread_id: &str) -> String {
        self.renamed_threads
            .get(thread_id)
            .cloned()
            .unwrap_or_else(|| thread_id.to_owned())
    }

    /// Whether the review holds the thread `thread_id` (a draft thread, an imported thread, or
    /// a pull request thread).
    #[must_use]
    pub fn has_thread(&self, thread_id: &str) -> bool {
        if thread_id.starts_with(REMOTE_PREFIX) {
            return self.remote.contains_key(thread_id);
        }
        if thread_id.starts_with(EXTERNAL_PREFIX) {
            return self.external.contains_key(thread_id);
        }
        self.drafts
            .iter()
            .any(|draft| draft.thread_id == thread_id && draft.anchor.reply_to.is_none())
    }

    /// The thread `exchange` is shown with: the thread it was asked from, while the review
    /// holds it.
    #[must_use]
    pub fn exchange_thread<'a>(&self, exchange: &'a ReviewAiExchange) -> Option<&'a str> {
        exchange
            .thread_id
            .as_deref()
            .filter(|thread_id| self.has_thread(thread_id))
    }

    /// Where `exchange` is shown: its thread's anchor while it is shown with a thread
    /// ([`Self::exchange_thread`]), else its own.
    #[must_use]
    pub fn exchange_anchor<'a>(&'a self, exchange: &'a ReviewAiExchange) -> &'a DraftAnchor {
        self.exchange_thread(exchange)
            .and_then(|thread_id| {
                self.drafts
                    .iter()
                    .chain(&self.external_drafts)
                    .chain(&self.remote_drafts)
                    .filter(|draft| draft.thread_id == thread_id)
                    .min_by_key(|draft| (draft.created_at_ms, draft.comment_id.as_str()))
            })
            .map_or(&exchange.anchor, |first| &first.anchor)
    }

    /// Record that the exchange `exchange_id`, which named no thread, was asked from
    /// `thread_id`, and save it so. Returns whether it changed.
    pub fn record_exchange_thread(&mut self, exchange_id: &str, thread_id: &str) -> bool {
        let Some(exchange) = self
            .exchanges
            .iter_mut()
            .find(|exchange| exchange.exchange_id == exchange_id && exchange.thread_id.is_none())
        else {
            return false;
        };
        exchange.thread_id = Some(thread_id.to_owned());
        if exchange.status != ReviewAiExchangeStatus::Pending {
            self.queue.push_back(Mutation::SaveExchange {
                exchange: Box::new(exchange.clone()),
            });
        }
        self.touch();
        true
    }

    /// The thread first saved under the local id `local` is `saved` from now on: exchanges
    /// naming it by its local id name it by `saved` and are saved again (a pending one is saved
    /// when its question is sent, and renamed then by [`Self::put_exchange`]).
    fn rename_exchange_threads(&mut self, local: &str, saved: &str) {
        if self.renamed_threads.len() >= MAX_SAVED_THREADS {
            self.renamed_threads.pop_first();
        }
        self.renamed_threads
            .insert(local.to_owned(), saved.to_owned());
        for exchange in &mut self.exchanges {
            if exchange.thread_id.as_deref() == Some(local) {
                exchange.thread_id = Some(saved.to_owned());
                if exchange.status != ReviewAiExchangeStatus::Pending {
                    self.queue.push_back(Mutation::SaveExchange {
                        exchange: Box::new(exchange.clone()),
                    });
                }
            }
        }
    }

    /// A suggestion by id.
    #[must_use]
    pub fn suggestion(&self, suggestion_id: &str) -> Option<&ReviewSuggestion> {
        self.suggestions
            .iter()
            .find(|suggestion| suggestion.suggestion_id == suggestion_id)
    }

    /// Draft comments (persisted or not).
    #[must_use]
    pub const fn draft_count(&self) -> usize {
        self.drafts.len()
    }

    /// Every suggestion.
    #[must_use]
    pub fn suggestions(&self) -> &[ReviewSuggestion] {
        &self.suggestions
    }

    /// Insert or replace a suggestion at once and queue its save (its id is its identity).
    pub fn save_suggestion(&mut self, suggestion: ReviewSuggestion) {
        let previous = if let Some(existing) = self
            .suggestions
            .iter_mut()
            .find(|existing| existing.suggestion_id == suggestion.suggestion_id)
        {
            Some(Box::new(std::mem::replace(existing, suggestion.clone())))
        } else {
            self.suggestions.push(suggestion.clone());
            None
        };
        self.queue.push_back(Mutation::SaveSuggestion {
            suggestion: Box::new(suggestion),
            previous,
        });
        self.touch();
    }

    /// Mutations queued or running.
    #[must_use]
    pub fn pending(&self) -> usize {
        self.queue.len() + usize::from(self.running.is_some())
    }

    /// Insert or replace an exchange (its id is its identity). An exchange naming a thread by
    /// the local id it had before its save completed names it by its persisted id instead, and
    /// is saved again that way.
    pub fn put_exchange(&mut self, mut exchange: ReviewAiExchange) {
        if let Some(saved) = exchange
            .thread_id
            .as_ref()
            .and_then(|thread| self.renamed_threads.get(thread))
        {
            exchange.thread_id = Some(saved.clone());
            if exchange.status != ReviewAiExchangeStatus::Pending {
                self.queue.push_back(Mutation::SaveExchange {
                    exchange: Box::new(exchange.clone()),
                });
            }
        }
        match self
            .exchanges
            .iter_mut()
            .find(|existing| existing.exchange_id == exchange.exchange_id)
        {
            Some(existing) => *existing = exchange,
            None => self.exchanges.push(exchange),
        }
        self.touch();
    }

    /// The thread a draft added as `local` was saved under, once saved (the most recent
    /// saves are remembered).
    #[must_use]
    pub fn saved_thread(&self, local: &str) -> Option<&str> {
        self.saved_threads.get(local).map(String::as_str)
    }

    /// Add a draft at once and queue its save. A reply joins `thread_id`; a new thread gets a
    /// local thread id until saved. Returns the local comment id.
    pub fn add_draft(
        &mut self,
        anchor: DraftAnchor,
        body: String,
        thread_id: Option<String>,
        classify: Option<(ReviewThreadKind, ReviewThreadSeverity)>,
        now_ms: u64,
    ) -> String {
        self.next_local += 1;
        let local = format!("{LOCAL_PREFIX}{}", self.next_local);
        let (kind, severity) = thread_id
            .as_deref()
            .and_then(|thread| {
                self.thread(thread)
                    .first()
                    .map(|first| (first.thread_kind, first.severity))
            })
            .or(classify)
            .unwrap_or_default();
        self.queue.push_back(Mutation::Save {
            local: local.clone(),
            thread: thread_id.clone(),
            anchor: anchor.clone(),
            body: body.clone(),
            classify: classify.filter(|value| *value != Default::default()),
            pin: None,
        });
        self.drafts.push(DraftComment {
            comment_id: local.clone(),
            thread_id: thread_id
                .unwrap_or_else(|| format!("{LOCAL_PREFIX}thread-{}", self.next_local)),
            anchor,
            body,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            session_id: None,
            resolved_at_ms: None,
            thread_kind: kind,
            severity,
        });
        self.touch();
        local
    }

    /// Keep the working-tree content `pin` names before the queued draft `local` is saved, and
    /// record it on its anchor.
    pub fn pin_draft(&mut self, local: &str, content: Option<ReviewContentPinRequest>) {
        for mutation in &mut self.queue {
            if let Mutation::Save { local: id, pin, .. } = mutation
                && id == local
            {
                *pin = content;
                return;
            }
        }
    }

    /// Change a persisted draft's body at once and queue the update.
    ///
    /// # Errors
    ///
    /// * When the draft does not exist or is not persisted yet.
    pub fn update_draft(&mut self, comment_id: &str, body: String) -> Result<(), String> {
        let draft = self.persisted_mut(comment_id)?;
        let previous = std::mem::replace(&mut draft.body, body.clone());
        self.queue.push_back(Mutation::Update {
            comment_id: comment_id.to_owned(),
            body,
            previous,
        });
        self.touch();
        Ok(())
    }

    /// Remove a persisted draft at once and queue the delete.
    ///
    /// # Errors
    ///
    /// * When the draft does not exist or is not persisted yet.
    pub fn delete_draft(&mut self, comment_id: &str) -> Result<(), String> {
        self.persisted_mut(comment_id)?;
        let index = self
            .drafts
            .iter()
            .position(|draft| draft.comment_id == comment_id)
            .ok_or_else(|| "comment not found".to_owned())?;
        let comment = self.drafts.remove(index);
        self.queue.push_back(Mutation::Delete { comment, index });
        self.touch();
        Ok(())
    }

    /// Resolve or reopen a thread at once and queue the change.
    ///
    /// # Errors
    ///
    /// * When the thread has no comments or is not persisted yet.
    pub fn resolve(&mut self, thread_id: &str, resolved: bool, now_ms: u64) -> Result<(), String> {
        let anchor = self.thread_anchor(thread_id)?;
        let mut previous = Vec::new();
        for draft in self
            .drafts
            .iter_mut()
            .filter(|draft| draft.thread_id == thread_id)
        {
            previous.push((draft.comment_id.clone(), draft.resolved_at_ms));
            draft.resolved_at_ms = resolved.then_some(now_ms);
        }
        self.queue.push_back(Mutation::Resolve {
            thread_id: thread_id.to_owned(),
            anchor,
            resolved,
            previous,
        });
        self.touch();
        Ok(())
    }

    /// Set a thread's kind and severity at once and queue the change.
    ///
    /// # Errors
    ///
    /// * When the thread has no comments or is not persisted yet.
    pub fn classify(
        &mut self,
        thread_id: &str,
        kind: ReviewThreadKind,
        severity: ReviewThreadSeverity,
    ) -> Result<(), String> {
        let anchor = self.thread_anchor(thread_id)?;
        let mut previous = None;
        for draft in self
            .drafts
            .iter_mut()
            .filter(|draft| draft.thread_id == thread_id)
        {
            previous.get_or_insert((draft.thread_kind, draft.severity));
            draft.thread_kind = kind;
            draft.severity = severity;
        }
        self.queue.push_back(Mutation::Classify {
            thread_id: thread_id.to_owned(),
            anchor,
            kind,
            severity,
            previous: previous.unwrap_or_default(),
        });
        self.touch();
        Ok(())
    }

    /// Put back the suggestion `id` as it was before a failed save (`None`: it was new).
    fn restore_suggestion(&mut self, id: &str, previous: Option<ReviewSuggestion>) {
        match previous {
            Some(previous) => {
                if let Some(existing) = self
                    .suggestions
                    .iter_mut()
                    .find(|existing| existing.suggestion_id == id)
                {
                    *existing = previous;
                }
            }
            None => self
                .suggestions
                .retain(|existing| existing.suggestion_id != id),
        }
    }

    /// Remove an AI exchange at once and queue the delete.
    ///
    /// # Errors
    ///
    /// * When the exchange does not exist.
    pub fn delete_exchange(&mut self, exchange_id: &str) -> Result<(), String> {
        let index = self
            .exchanges
            .iter()
            .position(|exchange| exchange.exchange_id == exchange_id)
            .ok_or_else(|| "AI exchange not found".to_owned())?;
        let exchange = self.exchanges.remove(index);
        self.queue.push_back(Mutation::DeleteExchange { exchange });
        self.touch();
        Ok(())
    }

    fn persisted_mut(&mut self, comment_id: &str) -> Result<&mut DraftComment, String> {
        if is_local(comment_id) {
            return Err("this comment is still being saved; try again after save".to_owned());
        }
        self.drafts
            .iter_mut()
            .find(|draft| draft.comment_id == comment_id)
            .ok_or_else(|| "comment not found".to_owned())
    }

    fn thread_anchor(&self, thread_id: &str) -> Result<DraftAnchor, String> {
        if is_local(thread_id) {
            return Err("this thread is still being saved; try again after save".to_owned());
        }
        self.drafts
            .iter()
            .find(|draft| draft.thread_id == thread_id)
            .map(|draft| draft.anchor.clone())
            .ok_or_else(|| "thread not found".to_owned())
    }

    /// The next mutation to run, when none is running.
    pub fn start_next(&mut self) -> Option<Mutation> {
        if self.running.is_some() {
            return None;
        }
        let next = self.queue.pop_front()?;
        self.running = Some(next.clone());
        Some(next)
    }

    /// Apply the result of the running mutation. Returns an error message when it failed (its
    /// change was rolled back).
    pub fn finish(&mut self, result: MutationResult) -> Option<String> {
        let mutation = self.running.take()?;
        self.touch();
        match (mutation, result) {
            (Mutation::Save { local, anchor, .. }, MutationResult::Saved(saved)) => {
                let saved = *saved;
                if self.saved_threads.len() >= MAX_SAVED_THREADS {
                    self.saved_threads.pop_first();
                }
                self.saved_threads
                    .insert(local.clone(), saved.thread_id.clone());
                let local_thread = self
                    .drafts
                    .iter()
                    .find(|draft| draft.comment_id == local)
                    .map(|draft| draft.thread_id.clone());
                if let Some(draft) = self
                    .drafts
                    .iter_mut()
                    .find(|draft| draft.comment_id == local)
                {
                    let (kind, severity) = (draft.thread_kind, draft.severity);
                    *draft = saved.clone();
                    draft.thread_kind = kind;
                    draft.severity = severity;
                }
                // Replies queued meanwhile go to this thread: their anchor learns its content.
                for queued in &mut self.queue {
                    if let Mutation::Save { anchor: reply, .. } = queued
                        && *reply == anchor
                    {
                        *reply = saved.anchor.clone();
                    }
                }
                // Queued changes of the thread address it by its persisted id from now on.
                if let Some(local_thread) = local_thread.filter(|thread| is_local(thread)) {
                    for draft in &mut self.drafts {
                        if draft.thread_id == local_thread {
                            draft.thread_id.clone_from(&saved.thread_id);
                        }
                    }
                    for queued in &mut self.queue {
                        if let Mutation::Save {
                            thread: Some(thread),
                            ..
                        } = queued
                            && *thread == local_thread
                        {
                            thread.clone_from(&saved.thread_id);
                        }
                    }
                    self.rename_exchange_threads(&local_thread, &saved.thread_id);
                }
                None
            }
            (mutation, MutationResult::Failed(error)) => Some(self.roll_back(mutation, &error)),
            _ => None,
        }
    }

    /// Undo a failed mutation's change. Returns the message.
    fn roll_back(&mut self, mutation: Mutation, error: &str) -> String {
        match mutation {
            Mutation::Save { local, .. } => {
                self.drafts.retain(|draft| draft.comment_id != local);
                format!("could not save the comment: {error}")
            }
            Mutation::Update {
                comment_id,
                previous,
                ..
            } => {
                if let Some(draft) = self
                    .drafts
                    .iter_mut()
                    .find(|draft| draft.comment_id == comment_id)
                {
                    draft.body = previous;
                }
                format!("could not update the comment: {error}")
            }
            Mutation::Delete { comment, index } => {
                let index = index.min(self.drafts.len());
                self.drafts.insert(index, comment);
                format!("could not delete the comment: {error}")
            }
            Mutation::Resolve { previous, .. } => {
                for (comment_id, resolved) in previous {
                    if let Some(draft) = self
                        .drafts
                        .iter_mut()
                        .find(|draft| draft.comment_id == comment_id)
                    {
                        draft.resolved_at_ms = resolved;
                    }
                }
                format!("could not change the thread: {error}")
            }
            Mutation::Classify {
                thread_id,
                previous,
                ..
            } => {
                for draft in self
                    .drafts
                    .iter_mut()
                    .filter(|draft| draft.thread_id == thread_id)
                {
                    (draft.thread_kind, draft.severity) = previous;
                }
                format!("could not change the thread: {error}")
            }
            Mutation::DeleteExchange { exchange } => {
                self.exchanges.push(exchange);
                format!("could not delete the AI exchange: {error}")
            }
            // The exchange keeps its thread here; the next change saves it again.
            Mutation::SaveExchange { .. } => format!("could not save the AI exchange: {error}"),
            Mutation::SaveSuggestion {
                suggestion,
                previous,
            } => {
                self.restore_suggestion(
                    &suggestion.suggestion_id,
                    previous.map(|previous| *previous),
                );
                format!("could not save the suggestion: {error}")
            }
        }
    }
}

/// A review-level anchor (imported threads that do not map onto the review).
fn review_anchor() -> DraftAnchor {
    DraftAnchor {
        group: None,
        kind: bcode_code_review_models::ReviewAnchorKind::Review,
        file_path: bcode_code_review::document::REVIEW_LEVEL_PATH.to_owned(),
        diff_row: 0,
        start_diff_row: None,
        end_diff_row: None,
        old_start: None,
        old_end: None,
        new_start: None,
        new_end: None,
        old_line: None,
        new_line: None,
        line_kind: bcode_code_review_models::ReviewLineKind::Context,
        is_file_anchor: false,
        surface_id: None,
        source_id: None,
        head_oid: None,
        blob_oid: None,
        other_blob_oid: None,
        reply_to: None,
    }
}

/// Whether `id` is a local (unsaved) comment or thread id.
#[must_use]
pub fn is_local(id: &str) -> bool {
    id.starts_with(LOCAL_PREFIX)
}

/// Whether `thread_id` is a thread of the store: not one that is still being saved, imported, or
/// of a pull request.
#[must_use]
pub fn is_stored_thread(thread_id: &str) -> bool {
    !is_local(thread_id)
        && !thread_id.starts_with(REMOTE_PREFIX)
        && !thread_id.starts_with(EXTERNAL_PREFIX)
}

/// Load every annotation of the review.
///
/// # Errors
///
/// Returns the first failing call's message.
pub async fn load(services: ReviewServices, scope: NoteScope) -> Result<LoadedNotes, String> {
    let drafts: ListDraftsResponse = services
        .call(ListDraftsRequest {
            repo_path: scope.repo_path.display().to_string(),
            target: scope.target.clone(),
            scope: scope.scope.clone(),
        })
        .await
        .map_err(|error| error.message)?;
    let exchanges: ListReviewAiExchangesResponse = services
        .call(ListReviewAiExchangesRequest {
            repo_path: scope.repo_path.display().to_string(),
            target: scope.target.clone(),
            scope: scope.scope.clone(),
        })
        .await
        .map_err(|error| error.message)?;
    let suggestions: ListReviewSuggestionsResponse = services
        .call(ListReviewSuggestionsRequest {
            repo_path: scope.repo_path.display().to_string(),
            target: scope.target.clone(),
            scope: scope.scope.clone(),
        })
        .await
        .map_err(|error| error.message)?;
    // External imports belong to durable workspaces.
    let external = if let Some(ReviewScope::Workspace { workspace_id, .. }) = &scope.scope
        && !bcode_code_review::scope::is_transient_scope_id(workspace_id)
    {
        let imports: Result<ListExternalReviewImportsResponse, _> = services
            .call(ListExternalReviewImportsRequest {
                repo_path: scope.repo_path.display().to_string(),
                workspace_id: workspace_id.clone(),
            })
            .await;
        imports.map_err(|error| error.message)?.records
    } else {
        Vec::new()
    };
    let published = publish_records(&services, &scope).await?;
    Ok(LoadedNotes {
        drafts: drafts.drafts,
        exchanges: exchanges.exchanges,
        suggestions: suggestions.suggestions,
        external,
        published,
    })
}

/// The publish records of the review with `scope`. One that is not saved has them under the id its
/// comments are kept under.
async fn publish_records(
    services: &ReviewServices,
    scope: &NoteScope,
) -> Result<Vec<ReviewPublishRecord>, String> {
    let Some(ReviewScope::Workspace { workspace_id, .. }) = &scope.scope else {
        return Ok(Vec::new());
    };
    let listed: ListPublishRecordsResponse = services
        .call(ListPublishRecordsRequest {
            repo_path: scope.repo_path.display().to_string(),
            workspace_id: workspace_id.clone(),
        })
        .await
        .map_err(|error| error.message)?;
    Ok(listed.records)
}

/// Record in `workspace` what the review with scope `from` published (saving a transient review,
/// after its drafts moved: a record counts for the threads that were there when it was made).
///
/// `drafts` are the review's drafts before they moved, and `moved` says which id each thread has
/// in `workspace`.
///
/// # Errors
///
/// Returns the first failing call's message.
pub async fn copy_publish_records(
    services: &ReviewServices,
    from: &NoteScope,
    workspace: &ReviewWorkspace,
    drafts: &[DraftComment],
    moved: &std::collections::BTreeMap<String, String>,
) -> Result<(), String> {
    for mut record in publish_records(services, from).await? {
        if !record.published_thread_ids.is_empty() {
            // The copy is made now, so a thread that was started after the record is left out here.
            let started = |thread_id: &str| {
                drafts
                    .iter()
                    .filter(|draft| draft.thread_id == thread_id)
                    .map(|draft| draft.created_at_ms)
                    .min()
            };
            (record.published_thread_ids, record.published_thread_anchors) = record
                .published_thread_ids
                .into_iter()
                .zip(record.published_thread_anchors)
                .filter(|(id, _)| started(id).is_some_and(|at_ms| at_ms <= record.created_at_ms))
                .filter_map(|(id, anchor)| Some((moved.get(&id)?.clone(), anchor)))
                .unzip();
        }
        services
            .call(SavePublishRecordRequest {
                workspace: workspace.clone(),
                review_id: record.review_id,
                publisher_id: record.publisher_id,
                submitted: record.submitted,
                published_thread_anchors: record.published_thread_anchors,
                published_thread_ids: record.published_thread_ids,
                output: record.output,
                message: record.message,
            })
            .await
            .map_err(|error| error.message)?;
    }
    Ok(())
}

/// Run one mutation.
pub async fn run(services: ReviewServices, scope: NoteScope, mutation: Mutation) -> MutationResult {
    let NoteScope {
        repo_path,
        target,
        scope,
    } = scope;
    let done = match mutation {
        Mutation::Save {
            thread,
            anchor,
            body,
            classify,
            pin,
            ..
        } => {
            let scope = NoteScope {
                repo_path,
                target,
                scope,
            };
            let anchor = pinned(&services, anchor, pin).await;
            // A reply to a thread that could not be saved starts it.
            let thread = thread.filter(|thread| !is_local(thread));
            return save(&services, scope, thread, anchor, body, classify)
                .await
                .unwrap_or_else(|error| MutationResult::Failed(error.message));
        }
        Mutation::Update {
            comment_id, body, ..
        } => services
            .call(UpdateDraftRequest {
                repo_path: repo_path.display().to_string(),
                target,
                scope,
                comment_id,
                body,
            })
            .await
            .map(drop),
        Mutation::Delete { comment, .. } => services
            .call(DeleteDraftRequest {
                repo_path: repo_path.display().to_string(),
                target,
                scope,
                comment_id: comment.comment_id,
            })
            .await
            .map(drop),
        Mutation::SaveSuggestion { suggestion, .. } => services
            .call(SaveReviewSuggestionRequest {
                repo_path: repo_path.display().to_string(),
                target,
                scope,
                suggestion: *suggestion,
            })
            .await
            .map(drop),
        mutation @ (Mutation::DeleteExchange { .. } | Mutation::SaveExchange { .. }) => {
            let scope = NoteScope {
                repo_path,
                target,
                scope,
            };
            run_exchange(&services, scope, mutation).await
        }
        mutation @ (Mutation::Resolve { .. } | Mutation::Classify { .. }) => {
            let scope = NoteScope {
                repo_path,
                target,
                scope,
            };
            run_thread(&services, scope, mutation).await
        }
    };
    done.map_or_else(
        |error| MutationResult::Failed(error.message),
        |()| MutationResult::Done,
    )
}

/// Run a change of a whole thread.
async fn run_thread(
    services: &ReviewServices,
    scope: NoteScope,
    mutation: Mutation,
) -> crate::services::ServiceResult<()> {
    let NoteScope {
        repo_path,
        target,
        scope,
    } = scope;
    match mutation {
        Mutation::Resolve {
            thread_id,
            anchor,
            resolved,
            ..
        } => services
            .call(ResolveThreadRequest {
                repo_path: repo_path.display().to_string(),
                target,
                scope,
                anchor,
                thread_id: Some(thread_id),
                resolved,
            })
            .await
            .map(drop),
        Mutation::Classify {
            thread_id,
            anchor,
            kind,
            severity,
            ..
        } => services
            .call(ClassifyThreadRequest {
                repo_path: repo_path.display().to_string(),
                target,
                scope,
                anchor,
                thread_id: Some(thread_id),
                thread_kind: kind,
                severity,
            })
            .await
            .map(drop),
        _ => Ok(()),
    }
}

/// Run a mutation of an AI exchange.
async fn run_exchange(
    services: &ReviewServices,
    scope: NoteScope,
    mutation: Mutation,
) -> crate::services::ServiceResult<()> {
    let NoteScope {
        repo_path,
        target,
        scope,
    } = scope;
    match mutation {
        Mutation::DeleteExchange { exchange } => services
            .call(DeleteReviewAiExchangeRequest {
                repo_path: repo_path.display().to_string(),
                target,
                scope,
                exchange_id: exchange.exchange_id,
            })
            .await
            .map(drop),
        Mutation::SaveExchange { exchange } => services
            .call(bcode_code_review_models::SaveReviewAiExchangeRequest {
                repo_path: repo_path.display().to_string(),
                target,
                scope,
                exchange: *exchange,
            })
            .await
            .map(|_: bcode_code_review_models::SaveReviewAiExchangeResponse| ()),
        _ => Ok(()),
    }
}

/// Move persisted drafts from `from` to `to` (saving a transient review).
///
/// Each draft is saved in `to`, each thread gets its kind, severity, and resolution there, and
/// the draft is then deleted from `from`. Drafts with local ids (not saved yet) are skipped.
/// Returns the id each moved thread has in `to`, by its id in `from` (a thread's id depends on
/// its review).
///
/// # Errors
///
/// Returns the first failing call's message; drafts moved before it stay moved.
pub async fn move_drafts(
    services: ReviewServices,
    from: NoteScope,
    to: NoteScope,
    mut drafts: Vec<DraftComment>,
) -> Result<std::collections::BTreeMap<String, String>, String> {
    drafts.retain(|draft| !is_local(&draft.comment_id));
    drafts.sort_by_key(|draft| draft.created_at_ms);
    let mut moved: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for draft in drafts {
        let joined = moved.get(&draft.thread_id).cloned();
        let first = joined.is_none();
        let saved: SaveDraftResponse = services
            .call(SaveDraftRequest {
                repo_path: to.repo_path.display().to_string(),
                target: to.target.clone(),
                scope: to.scope.clone(),
                anchor: draft.anchor.clone(),
                thread_id: joined,
                body: draft.body.clone(),
            })
            .await
            .map_err(|error| error.message)?;
        let thread_id = saved.draft.thread_id;
        moved.insert(draft.thread_id.clone(), thread_id.clone());
        if first {
            let _: ClassifyThreadResponse = services
                .call(ClassifyThreadRequest {
                    repo_path: to.repo_path.display().to_string(),
                    target: to.target.clone(),
                    scope: to.scope.clone(),
                    anchor: draft.anchor.clone(),
                    thread_id: Some(thread_id.clone()),
                    thread_kind: draft.thread_kind,
                    severity: draft.severity,
                })
                .await
                .map_err(|error| error.message)?;
            if draft.resolved_at_ms.is_some() {
                services
                    .call(ResolveThreadRequest {
                        repo_path: to.repo_path.display().to_string(),
                        target: to.target.clone(),
                        scope: to.scope.clone(),
                        anchor: draft.anchor.clone(),
                        thread_id: Some(thread_id),
                        resolved: true,
                    })
                    .await
                    .map_err(|error| error.message)?;
            }
        }
        services
            .call(DeleteDraftRequest {
                repo_path: from.repo_path.display().to_string(),
                target: from.target.clone(),
                scope: from.scope.clone(),
                comment_id: draft.comment_id.clone(),
            })
            .await
            .map_err(|error| error.message)?;
    }
    Ok(moved)
}

/// Move AI exchanges and suggestions from `from` to `to` (saving a transient review).
///
/// Their ids are unique across scopes (a save of an existing id updates it in its own scope),
/// so each is deleted from `from` first and then saved in `to`; when that save fails it is
/// saved back in `from`.
///
/// # Errors
///
/// Returns the first failing call's message; annotations moved before it stay moved.
pub async fn move_agent_notes(
    services: ReviewServices,
    from: NoteScope,
    to: NoteScope,
    exchanges: Vec<ReviewAiExchange>,
    suggestions: Vec<ReviewSuggestion>,
) -> Result<(), String> {
    use bcode_code_review_models::{DeleteReviewSuggestionRequest, SaveReviewAiExchangeRequest};
    let services = &services;
    let save_exchange = |scope: &NoteScope, exchange: ReviewAiExchange| {
        let request = SaveReviewAiExchangeRequest {
            repo_path: scope.repo_path.display().to_string(),
            target: scope.target.clone(),
            scope: scope.scope.clone(),
            exchange,
        };
        async move { services.call(request).await }
    };
    for exchange in exchanges {
        services
            .call(DeleteReviewAiExchangeRequest {
                repo_path: from.repo_path.display().to_string(),
                target: from.target.clone(),
                scope: from.scope.clone(),
                exchange_id: exchange.exchange_id.clone(),
            })
            .await
            .map_err(|error| error.message)?;
        if let Err(error) = save_exchange(&to, exchange.clone()).await {
            let _ = save_exchange(&from, exchange).await;
            return Err(error.message);
        }
    }
    let save_suggestion = |scope: &NoteScope, suggestion: ReviewSuggestion| {
        let request = SaveReviewSuggestionRequest {
            repo_path: scope.repo_path.display().to_string(),
            target: scope.target.clone(),
            scope: scope.scope.clone(),
            suggestion,
        };
        async move { services.call(request).await }
    };
    for suggestion in suggestions {
        services
            .call(DeleteReviewSuggestionRequest {
                repo_path: from.repo_path.display().to_string(),
                target: from.target.clone(),
                scope: from.scope.clone(),
                suggestion_id: suggestion.suggestion_id.clone(),
            })
            .await
            .map_err(|error| error.message)?;
        if let Err(error) = save_suggestion(&to, suggestion.clone()).await {
            let _ = save_suggestion(&from, suggestion).await;
            return Err(error.message);
        }
    }
    Ok(())
}

/// `anchor` with the blob of the working-tree content `pin` keeps.
///
/// A file that no longer has the commented lines, or content that cannot be kept, leaves the
/// anchor as it is.
pub async fn pinned(
    services: &ReviewServices,
    mut anchor: DraftAnchor,
    pin: Option<ReviewContentPinRequest>,
) -> DraftAnchor {
    let Some(pin) = pin else { return anchor };
    let kept: Result<ReviewContentPinResponse, _> = services.call(pin).await;
    let Some(blob) = kept.ok().and_then(|kept| kept.blob_oid) else {
        return anchor;
    };
    let ends_on_old = match bcode_code_review::document::target_of(&anchor) {
        bcode_code_review::document::AnchorTarget::Lines(lines) => {
            lines.end_side == bcode_code_review_models::ReviewLineSide::Old
        }
        _ => return anchor,
    };
    if ends_on_old {
        anchor.other_blob_oid.get_or_insert(blob);
    } else {
        anchor.blob_oid.get_or_insert(blob);
    }
    anchor
}

/// Save a draft, then give a new thread its kind and severity.
async fn save(
    services: &ReviewServices,
    scope: NoteScope,
    thread: Option<String>,
    anchor: DraftAnchor,
    body: String,
    classify: Option<(ReviewThreadKind, ReviewThreadSeverity)>,
) -> Result<MutationResult, bcode_code_review::provider::ProviderCallError> {
    let NoteScope {
        repo_path,
        target,
        scope,
    } = scope;
    let saved: SaveDraftResponse = services
        .call(SaveDraftRequest {
            repo_path: repo_path.display().to_string(),
            target: target.clone(),
            scope: scope.clone(),
            anchor: anchor.clone(),
            thread_id: thread,
            body,
        })
        .await?;
    if let Some((kind, severity)) = classify {
        let _: ClassifyThreadResponse = services
            .call(ClassifyThreadRequest {
                repo_path: repo_path.display().to_string(),
                target,
                scope,
                anchor,
                thread_id: Some(saved.draft.thread_id.clone()),
                thread_kind: kind,
                severity,
            })
            .await?;
    }
    Ok(MutationResult::Saved(Box::new(saved.draft)))
}

/// The next value of a thread kind, cycling.
#[must_use]
pub const fn next_kind(kind: ReviewThreadKind) -> ReviewThreadKind {
    match kind {
        ReviewThreadKind::Note => ReviewThreadKind::Question,
        ReviewThreadKind::Question => ReviewThreadKind::Todo,
        ReviewThreadKind::Todo => ReviewThreadKind::Finding,
        ReviewThreadKind::Finding => ReviewThreadKind::Summary,
        ReviewThreadKind::Summary => ReviewThreadKind::Note,
    }
}

/// The next value of a thread severity, cycling.
#[must_use]
pub const fn next_severity(severity: ReviewThreadSeverity) -> ReviewThreadSeverity {
    match severity {
        ReviewThreadSeverity::Info => ReviewThreadSeverity::Nit,
        ReviewThreadSeverity::Nit => ReviewThreadSeverity::Warning,
        ReviewThreadSeverity::Warning => ReviewThreadSeverity::Blocker,
        ReviewThreadSeverity::Blocker => ReviewThreadSeverity::Info,
    }
}

/// Display label of a thread kind.
#[must_use]
pub const fn kind_label(kind: ReviewThreadKind) -> &'static str {
    match kind {
        ReviewThreadKind::Note => "note",
        ReviewThreadKind::Question => "question",
        ReviewThreadKind::Todo => "todo",
        ReviewThreadKind::Finding => "finding",
        ReviewThreadKind::Summary => "summary",
    }
}

/// Display label of a thread severity.
#[must_use]
pub const fn severity_label(severity: ReviewThreadSeverity) -> &'static str {
    match severity {
        ReviewThreadSeverity::Info => "info",
        ReviewThreadSeverity::Nit => "nit",
        ReviewThreadSeverity::Warning => "warning",
        ReviewThreadSeverity::Blocker => "blocker",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_code_review_models::{ReviewAnchorKind, ReviewLineKind};

    fn anchor() -> DraftAnchor {
        DraftAnchor {
            group: None,
            kind: ReviewAnchorKind::File,
            file_path: "a.rs".to_owned(),
            diff_row: 0,
            start_diff_row: None,
            end_diff_row: None,
            old_start: None,
            old_end: None,
            new_start: None,
            new_end: None,
            old_line: None,
            new_line: None,
            line_kind: ReviewLineKind::Context,
            is_file_anchor: false,
            surface_id: None,
            source_id: None,
            head_oid: None,
            blob_oid: None,
            other_blob_oid: None,
            reply_to: None,
        }
    }

    fn persisted(local: &DraftComment, id: &str) -> DraftComment {
        DraftComment {
            comment_id: id.to_owned(),
            thread_id: "thread-1".to_owned(),
            ..local.clone()
        }
    }

    #[test]
    fn saves_reconcile_by_job_and_rename_local_threads() {
        let mut notes = ReviewNotes::default();
        let local = notes.add_draft(anchor(), "first".to_owned(), None, None, 1);
        assert!(is_local(&local));
        assert!(
            notes.update_draft(&local, "x".to_owned()).is_err(),
            "local drafts are not editable"
        );
        let job = notes.start_next().expect("save queued");
        assert!(notes.start_next().is_none(), "one job at a time");
        assert!(matches!(job, Mutation::Save { .. }));
        let draft = notes.comment(&local).cloned().expect("local draft");
        assert_eq!(
            notes.finish(MutationResult::Saved(Box::new(persisted(&draft, "c1")))),
            None
        );
        assert!(notes.comment(&local).is_none());
        assert_eq!(notes.thread("thread-1").len(), 1);
        notes
            .update_draft("c1", "edited".to_owned())
            .expect("persisted drafts are editable");
        assert_eq!(
            notes.comment("c1").map(|draft| draft.body.as_str()),
            Some("edited")
        );
    }

    #[test]
    fn a_reply_names_the_thread_it_joins() {
        let thread_of = |job: Option<Mutation>| match job {
            Some(Mutation::Save { thread, .. }) => thread,
            other => panic!("a save: {other:?}"),
        };
        let mut notes = ReviewNotes::default();
        let local = notes.add_draft(anchor(), "first".to_owned(), None, None, 1);
        let draft = notes.comment(&local).cloned().expect("local draft");
        // Written before the thread was saved, and after.
        notes.add_draft(
            anchor(),
            "early".to_owned(),
            Some(draft.thread_id.clone()),
            None,
            2,
        );
        assert_eq!(thread_of(notes.start_next()), None);
        notes.finish(MutationResult::Saved(Box::new(persisted(&draft, "c1"))));
        notes.add_draft(
            anchor(),
            "late".to_owned(),
            Some("thread-1".to_owned()),
            None,
            3,
        );
        for _ in 0..2 {
            assert_eq!(thread_of(notes.start_next()).as_deref(), Some("thread-1"));
            notes.finish(MutationResult::Done);
        }
    }

    fn exchange(
        id: &str,
        thread: Option<&str>,
        status: ReviewAiExchangeStatus,
    ) -> ReviewAiExchange {
        ReviewAiExchange {
            schema_version: bcode_code_review_models::REVIEW_AI_EXCHANGE_SCHEMA_VERSION,
            exchange_id: id.to_owned(),
            anchor: anchor(),
            thread_id: thread.map(str::to_owned),
            question: "why?".to_owned(),
            session_id: Some("s".to_owned()),
            status,
            error: None,
            created_at_ms: 2,
            updated_at_ms: 2,
        }
    }

    fn saved_exchanges(notes: &mut ReviewNotes) -> Vec<ReviewAiExchange> {
        let mut saved = Vec::new();
        while let Some(job) = notes.start_next() {
            if let Mutation::SaveExchange { exchange } = &job {
                saved.push((**exchange).clone());
            }
            notes.finish(MutationResult::Done);
        }
        saved
    }

    #[test]
    fn a_question_asked_from_a_thread_before_its_save_names_its_saved_id() {
        let mut notes = ReviewNotes::default();
        let local = notes.add_draft(anchor(), "first".to_owned(), None, None, 1);
        let local_thread = notes.comment(&local).expect("local").thread_id.clone();
        // One question answered already, one still on its way.
        notes.put_exchange(exchange(
            "linked",
            Some(&local_thread),
            ReviewAiExchangeStatus::Linked,
        ));
        notes.put_exchange(exchange(
            "pending",
            Some(&local_thread),
            ReviewAiExchangeStatus::Pending,
        ));
        assert!(notes.has_thread(&local_thread));
        let draft = notes.comment(&local).cloned().expect("local draft");
        notes.start_next();
        notes.finish(MutationResult::Saved(Box::new(persisted(&draft, "c1"))));
        let named = |notes: &ReviewNotes, id: &str| {
            notes
                .exchange(id)
                .and_then(|exchange| exchange.thread_id.clone())
        };
        assert_eq!(named(&notes, "linked").as_deref(), Some("thread-1"));
        assert_eq!(named(&notes, "pending").as_deref(), Some("thread-1"));
        let saved = saved_exchanges(&mut notes);
        assert_eq!(
            saved
                .iter()
                .map(|exchange| exchange.exchange_id.as_str())
                .collect::<Vec<_>>(),
            ["linked"],
            "a pending question is saved when it is sent"
        );
        // The pending question comes back from its send naming the local id.
        notes.put_exchange(exchange(
            "pending",
            Some(&local_thread),
            ReviewAiExchangeStatus::Linked,
        ));
        assert_eq!(named(&notes, "pending").as_deref(), Some("thread-1"));
        assert_eq!(saved_exchanges(&mut notes).len(), 1);
        assert_eq!(notes.current_thread_id(&local_thread), "thread-1");
        let shown = notes.exchange("pending").expect("pending").clone();
        assert_eq!(notes.exchange_thread(&shown), Some("thread-1"));
    }

    #[test]
    fn a_recorded_thread_is_saved_once_and_shows_its_thread_anchor() {
        let mut notes = ReviewNotes::default();
        let mut on_line = anchor();
        on_line.kind = ReviewAnchorKind::Range;
        on_line.new_line = Some(4);
        let local = notes.add_draft(on_line.clone(), "first".to_owned(), None, None, 1);
        let draft = notes.comment(&local).cloned().expect("local draft");
        notes.start_next();
        notes.finish(MutationResult::Saved(Box::new(persisted(&draft, "c1"))));
        notes.put_exchange(exchange("old", None, ReviewAiExchangeStatus::Linked));
        let old = notes.exchange("old").expect("old").clone();
        assert_eq!(notes.exchange_anchor(&old), &anchor());
        assert!(notes.record_exchange_thread("old", "thread-1"));
        assert!(
            !notes.record_exchange_thread("old", "thread-2"),
            "a recorded thread stays"
        );
        let saved = saved_exchanges(&mut notes);
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].thread_id.as_deref(), Some("thread-1"));
        let old = notes.exchange("old").expect("old").clone();
        assert_eq!(notes.exchange_anchor(&old), &on_line);
        // Without its thread it is shown at its own anchor again.
        notes.delete_draft("c1").expect("delete");
        assert_eq!(notes.exchange_thread(&old), None);
        assert_eq!(notes.exchange_anchor(&old), &anchor());
    }

    #[test]
    fn failed_mutations_roll_back_only_their_own_change() {
        let mut notes = ReviewNotes::default();
        let local = notes.add_draft(anchor(), "body".to_owned(), None, None, 1);
        let draft = notes.comment(&local).cloned().expect("local");
        notes.start_next();
        notes.finish(MutationResult::Saved(Box::new(persisted(&draft, "c1"))));
        notes.resolve("thread-1", true, 5).expect("resolve");
        notes.delete_draft("c1").expect("delete");
        assert!(notes.comment("c1").is_none());
        notes.start_next();
        assert_eq!(
            notes.finish(MutationResult::Done),
            None,
            "resolve succeeded"
        );
        notes.start_next();
        let error = notes.finish(MutationResult::Failed("offline".to_owned()));
        assert!(error.is_some_and(|error| error.contains("offline")));
        let restored = notes.comment("c1").expect("delete rolled back");
        assert_eq!(
            restored.resolved_at_ms,
            Some(5),
            "the resolve stays applied"
        );
    }
}
