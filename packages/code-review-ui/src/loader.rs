//! Asynchronous work of the review surface: opening a review, serving document needs, reading
//! whole blobs for highlighting, change tokens, and saving presentation state.
//!
//! Every function here runs on a host-spawned task and reports through the [`Inbox`]; the
//! surface drains the inbox from `poll`, so frames never wait on a service.

#[cfg(test)]
mod series_tests;

#[cfg(test)]
#[test]
fn a_reload_during_delivery_invalidates_only_the_superseded_open() {
    let inbox = Inbox::default();
    let cancel = bcode_code_review::provider::Cancel::default();
    let first = inbox.scoped(&cancel);
    first.push(Message::Stage("opening".into()));
    first.push(Message::OpenFailed("obsolete".into()));
    inbox.push(Message::Stage("unrelated".into()));
    let mut batch = inbox.current_messages();
    assert!(matches!(batch.next(), Some(Message::Stage(text)) if text == "opening"));
    cancel.cancel();
    first.push(Message::OpenFailed("late".into()));
    inbox
        .scoped(&bcode_code_review::provider::Cancel::default())
        .push(Message::Stage("replacement".into()));
    assert!(matches!(batch.next(), Some(Message::Stage(text)) if text == "unrelated"));
    assert!(batch.next().is_none());
    let next = inbox.drain();
    assert!(matches!(next.as_slice(), [Message::Stage(text)] if text == "replacement"));
}

use crate::services::ReviewServices;
use bcode_code_review::document::{DocumentNeed, SourceInput, SourceStack, Ticket};
use bcode_code_review::provider::ProviderCallError;
use bcode_code_review::session;
use bcode_code_review_models::{
    GetReviewWorkspaceRequest, REVIEW_BLOB_LINES_MAX_COUNT, REVIEW_PATCH_IDS_MAX_PATHS,
    ResolvedSource, ResolvedSourceMode, ReviewBlobLinesRequest, ReviewBlobLinesResponse,
    ReviewBlobSelector, ReviewFileHunksResponse, ReviewIndexFlag, ReviewPatchIdsRequest,
    ReviewPatchIdsResponse, ReviewSource, ReviewSourceDiagnostic, ReviewSourceKind,
    ReviewSourcesTokenRequest, ReviewSourcesTokenResponse, ReviewStackAttributionResponse,
    ReviewWorkspace, RevisionRef,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Where annotations whose file changed are now, as asked for one document.
#[derive(Debug)]
pub struct Followed {
    /// Document generation the question was asked for.
    pub generation: u64,
    /// Ticket of the question.
    pub ticket: Ticket,
    /// The question.
    pub request: bcode_code_review_models::ReviewCommentsFollowRequest,
    /// The answer, or why there is none.
    pub result: Result<bcode_code_review_models::ReviewCommentsFollowResponse, String>,
}

/// Results delivered from spawned work to the surface.
#[derive(Debug)]
pub enum Message {
    /// What opening is doing, for the loading screen.
    Stage(String),
    /// A commit series discovered after the first frame; arrives before any of its groups.
    CommitSeries(session::CommitSeriesState),
    /// The review opened (possibly with sources still loading; see [`Opened::complete`]).
    Opened(Box<Opened>),
    /// The review could not be opened.
    OpenFailed(String),
    /// A source arrived after the first frame: listed, or pending (see [`Arrived`]).
    Arrived(Box<Arrived>),
    /// A source failed after the first frame.
    SourceFailed(ReviewSourceDiagnostic),
    /// The review's stack, as its provider resolved or confirmed it (or as remembered).
    StackConfirmed(Box<session::StackNews>),
    /// What is still loading after the first frame (`None`: nothing).
    Filling(Option<String>),
    /// The stack's history (quietly loaded, for the layer strip), or why it could not be.
    History(Result<bcode_code_review_models::StackTimeline, String>),
    /// The stack's history for the history panel, or why it could not be read.
    HistoryPanel(Result<bcode_code_review_models::StackTimeline, String>),
    /// Pull request conversation work finished.
    Conversation(Box<super::surface::ConversationMessage>),
    /// The review's guides were read (load `generation`), or why they could not be.
    Guide {
        /// The guide load this answers.
        generation: u64,
        /// What was read.
        result: Result<Box<super::guide::GuideLoaded>, String>,
    },
    /// A file the context peek shows was read (for `citation`), or why it could not be.
    Peek {
        /// The citation peeked at.
        citation: String,
        /// The file's lines.
        result: Result<Vec<String>, String>,
    },
    /// How many guide versions a stopped turn was writing were marked stopped, or why not.
    GuideStopped(Result<usize, String>),
    /// Pages the assistant wrote were attached to the review's pages guide.
    PagesAttached(super::surface::PagesAttached),
    /// The pages guide version a finished turn wrote was completed.
    PagesCompleted,
    /// A guide review action (reviewed, comment, expand, ask, promote, discard,
    /// restructure) finished.
    GuideReview(Box<super::surface::GuideReviewDone>),
    /// Guide refresh or since-guide work finished.
    GuideLifecycle(Box<super::surface::LifecycleDone>),
    /// Where a guide export was written, or why not.
    GuideExported(Result<String, String>),
    /// What opened the guide in a browser (a served page's address or an exported file), or
    /// why it could not be opened.
    GuideOpened(Result<String, String>),
    /// Fan-out work finished.
    GuideFanOut(Box<super::surface::FanOutDone>),
    /// A session's earlier user messages were searched for the threads questions were asked
    /// from: each exchange id with the review tools' id of its thread, and every exchange id
    /// searched for.
    ExchangeHistory {
        /// Exchanges whose thread was found, with that thread's tool id.
        found: Vec<(String, String)>,
        /// Every exchange searched for.
        searched: Vec<String>,
    },
    /// Every source arrived: the change token taken after them.
    Filled {
        /// Change token, when it could be taken.
        token: Option<String>,
        /// Whether a source reads the working tree.
        working_tree: bool,
    },
    /// Result of one document need.
    Need {
        /// Document generation the need was issued for.
        generation: u64,
        /// Ticket of the need.
        ticket: Ticket,
        /// Outcome.
        result: NeedResult,
    },
    /// Where annotations whose file changed are now (see
    /// [`bcode_code_review::document::ReviewDocument::take_follow`]).
    Followed(Box<Followed>),
    /// Whole text of one blob side, for highlighting.
    BlobText {
        /// Cache key of the highlight to produce.
        key: super::syntax::SyntaxKey,
        /// Cancellation flag of the job.
        token: super::syntax::JobToken,
        /// Path used to pick the grammar.
        path: String,
        /// Text, or `None` when the blob is binary, too large, or unreadable.
        text: Option<String>,
    },
    /// Highlighted lines of one blob side: the lines done so far, or the finished highlight.
    Highlighted {
        /// Cache key of the highlight.
        key: super::syntax::SyntaxKey,
        /// Tokens, or `None` when highlighting was skipped.
        text: Option<Arc<bcode_syntax_render::HighlightedText>>,
        /// Whether `text` covers the whole blob.
        complete: bool,
        /// Cancellation flag of the job that produced it.
        token: super::syntax::JobToken,
    },
    /// A change token for refresh detection.
    Token {
        /// Token, or the failure message.
        result: Result<String, String>,
        /// Whether the user asked for the refresh (reported in the status line).
        manual: bool,
    },
    /// A workspace save finished, with the record it wrote.
    Saved(Result<Box<bcode_code_review_models::ReviewWorkspace>, crate::surface::SaveFailure>),
    /// A transient review was saved as a durable one (or failed to).
    SavedAs(Box<Result<bcode_code_review_models::ReviewWorkspace, String>>),
    /// The review's annotations were listed.
    NotesLoaded {
        /// Document generation they were listed for.
        generation: u64,
        /// Annotations, or the failure message.
        result: Result<super::notes::LoadedNotes, String>,
    },
    /// The running annotation mutation finished.
    NoteDone(super::notes::MutationResult),
    /// Work of the publish flow finished.
    Publish(super::publish::FlowResult),
    /// Work of the import flow finished.
    Import(super::import::ImportResult),
    /// The reviewer's looks at the review's layers were listed.
    Looks(
        Vec<super::conversation::PullKey>,
        Result<Vec<bcode_code_review_models::LayerLook>, String>,
    ),
    /// Layers were compared with their baselines.
    Compared(Result<Vec<bcode_code_review_models::LayerDelta>, String>),
    /// A layer's version steps (each pair of consecutive available versions compared).
    CompareSteps(Box<StepsArrived>),
    /// Paths matching the composer's `@word`, for the completion tagged `generation`.
    PathCompletions {
        /// Completion generation the search was made for.
        generation: u64,
        /// Matching paths, or why the search failed.
        result: Result<bcode_code_review_models::ReviewFilesSearchResponse, String>,
    },
    /// A permission answer or a stop of an AI card's session finished.
    Feed(crate::agent::FeedOutcome),
    /// Reflection work for finished review tool calls finished.
    Tools(Box<super::surface::ToolsResult>),
    /// Permission bypass was set on some of the review's agent sessions.
    Bypass(Box<super::surface::bypass::BypassDone>),
    /// An AI question finished: the linked exchange, or the exchange as recorded and the error.
    Asked(
        Box<
            Result<
                bcode_code_review_models::ReviewAiExchange,
                Box<(bcode_code_review_models::ReviewAiExchange, String)>,
            >,
        >,
    ),
}

/// Outcome of one document need.
#[derive(Debug)]
pub enum NeedResult {
    /// `file-hunks-get` answer.
    Hunks(Box<ReviewFileHunksResponse>),
    /// `blob-lines-get` answer.
    BlobLines(Box<ReviewBlobLinesResponse>),
    /// `stack-attribution` answer.
    Attribution(Box<ReviewStackAttributionResponse>),
    /// `compare-marks` answer.
    Marks(Box<bcode_code_review_models::ReviewCompareMarksResponse>),
    /// `worktree-marks` answer.
    WorktreeMarks(Box<bcode_code_review_models::ReviewWorktreeMarksResponse>),
    /// The call failed.
    Failed(String),
}

/// Shared queue of results.
#[derive(Debug, Clone, Default)]
pub struct Inbox {
    queue: Arc<Mutex<Vec<Delivery>>>,
    open: Option<bcode_code_review::provider::Cancel>,
}

#[derive(Debug)]
struct Delivery {
    open: Option<bcode_code_review::provider::Cancel>,
    message: Message,
}

impl Inbox {
    /// A sender for this open only. Closing or superseding it invalidates queued answers too.
    fn scoped(&self, cancel: &bcode_code_review::provider::Cancel) -> Self {
        Self {
            queue: Arc::clone(&self.queue),
            open: Some(cancel.clone()),
        }
    }

    /// Queue one result.
    pub fn push(&self, message: Message) {
        if self
            .open
            .as_ref()
            .is_some_and(bcode_code_review::provider::Cancel::is_cancelled)
        {
            return;
        }
        if let Ok(mut queue) = self.queue.lock() {
            queue.push(Delivery {
                open: self.open.clone(),
                message,
            });
        }
    }

    /// Drain in order, checking cancellation at each delivery (handling an earlier message
    /// may itself start a new open). The queue lock is released before invoking the caller.
    pub fn current_messages(&self) -> impl Iterator<Item = Message> + use<> {
        let batch = self
            .queue
            .lock()
            .map_or_default(|mut q| std::mem::take(&mut *q));
        batch.into_iter().filter_map(|delivery| {
            (!delivery
                .open
                .as_ref()
                .is_some_and(bcode_code_review::provider::Cancel::is_cancelled))
            .then_some(delivery.message)
        })
    }

    /// Collect currently valid deliveries for inspection. Interactive consumers should use
    /// `current_messages` so a reload triggered mid-batch invalidates later deliveries.
    #[must_use]
    pub fn drain(&self) -> Vec<Message> {
        self.current_messages().collect()
    }
}

/// An opened review: document inputs plus what refresh needs.
#[derive(Debug)]
pub struct Opened {
    /// Commit-series descriptions known at this frame, including unlisted member labels.
    pub commit_series: BTreeMap<String, session::CommitSeriesState>,
    /// One input per resolved source (or part).
    pub inputs: Vec<SourceInput>,
    /// Per-source diagnostics.
    pub diagnostics: Vec<ReviewSourceDiagnostic>,
    /// Change token taken right after resolution.
    pub token: Option<String>,
    /// Whether any source reads the working tree (the token must cover it).
    pub working_tree: bool,
    /// Diff fingerprints and working-tree content ids of marked files, per source id, so viewed
    /// files show as viewed on the first frame.
    pub fingerprints: Vec<(String, ReviewPatchIdsResponse)>,
    /// The viewed state stored for an unsaved review's target, when asked for.
    pub stored_viewed: Option<ReviewWorkspace>,
    /// Every source is listed; when `false`, the others follow as [`Message::Arrived`] or
    /// [`Message::SourceFailed`], and [`Message::Filled`] ends them.
    pub complete: bool,
    /// What each source cut to its file limit says (see
    /// [`bcode_code_review_models::listing_truncated_message`]).
    pub truncated: Vec<String>,
    /// Stack confirmations retained when an atomic refresh does not stream events.
    pub stacks: Vec<session::StackNews>,
}

/// Viewed state an opening review loads before its first frame.
#[derive(Debug, Clone, Default)]
pub struct ViewedInputs {
    /// Paths the review's viewed marks name; files at (or renamed from) them get their
    /// fingerprints.
    pub marked: BTreeSet<String>,
    /// For an unsaved review: the scope id its viewed state is stored under
    /// ([`bcode_code_review::scope::annotation_workspace_id`]).
    pub transient_scope: Option<String>,
}

/// Fingerprints loaded while opening a review at most; files beyond get theirs with their hunks.
const MAX_OPEN_FINGERPRINTS: usize = 2_000;

/// A layer's version steps, computed for the head the layer showed when they were asked for.
#[derive(Debug)]
pub struct StepsArrived {
    /// The pull request.
    pub pull: super::conversation::PullKey,
    /// The head the layer showed.
    pub head: String,
    /// The number (1-based) of the version the layer showed.
    pub current_version: usize,
    /// Each step asked: its pair, and its older and newer version numbers (1-based).
    pub versions: Vec<(bcode_code_review_models::LayerPair, usize, usize)>,
    /// The steps compared.
    pub result: Result<Vec<bcode_code_review_models::LayerDelta>, String>,
}

/// A source that arrived after the first frame.
#[derive(Debug)]
pub struct Arrived {
    /// Its document group (loading while it is only pending).
    pub input: SourceInput,
    /// Its index among the review's included sources (workspace order).
    pub position: usize,
    /// Insertion index among the currently known document groups, including sibling parts.
    pub group_position: usize,
    /// Fingerprints of its files with viewed marks.
    pub fingerprints: Option<(String, ReviewPatchIdsResponse)>,
    /// What it says when its listing was cut to its file limit.
    pub truncated: Option<String>,
}

/// How [`open`] runs.
#[derive(Debug, Clone, Default)]
pub struct OpenOptions {
    /// Current grouping demand, from persisted or transient presentation state.
    pub series_views: BTreeMap<String, bcode_code_review_models::ReviewSeriesPresentation>,
    /// What the first frame's viewed state needs.
    pub viewed: ViewedInputs,
    /// The source to make ready first.
    pub first: Option<String>,
    /// Push the review through the inbox as it arrives (see [`open`]).
    pub stream: bool,
    /// Set when the review no longer wants the open.
    pub cancel: bcode_code_review::provider::Cancel,
    /// How browse sources list: ignored files, and the file limit.
    pub browse: bcode_code_review_models::BrowseOptions,
}

/// Open into the surface inbox, fencing every message, including terminal errors and atomic
/// refresh snapshots, with the same cancellation token as the progressive results.
pub async fn open_into(
    services: ReviewServices,
    repo_path: PathBuf,
    sources: Vec<ReviewSource>,
    inbox: Inbox,
    options: OpenOptions,
) {
    let destination = inbox.scoped(&options.cancel);
    match open(services, repo_path, sources, inbox, options).await {
        Ok(Some(opened)) => destination.push(Message::Opened(Box::new(opened))),
        Err(error) => destination.push(Message::OpenFailed(error)),
        Ok(None) => {}
    }
}

/// Open a review progressively ([`bcode_code_review::session::open`]).
///
/// The session runs on a blocking thread and reports through a channel. Before the first frame,
/// stages become [`Message::Stage`]. With [`OpenOptions::stream`], the first frame is pushed as an
/// incomplete [`Message::Opened`] as soon as the first source is listed (with the others known so
/// far as loading groups); every later source as [`Message::Arrived`] or
/// [`Message::SourceFailed`]; what is still loading as [`Message::Filling`]; stacks as
/// [`Message::StackConfirmed`]; and the end as [`Message::Filled`]. The answer is then `None`.
/// Without it (a refresh, which keeps showing the old review until the new one is whole) nothing
/// is pushed and the answer is the whole review; so it is too when no source could be listed.
///
/// Each [`Opened`] carries what its first frame's viewed state needs: an unsaved review's stored
/// viewed state and the fingerprints of files with viewed marks (bounded; failures leave them to
/// their hunks). [`OpenOptions::cancel`] stops the open (and providers that check it) when the
/// review no longer wants it.
///
/// # Errors
///
/// Returns a message when opening fails as a whole; per-source failures are diagnostics.
pub async fn open(
    services: ReviewServices,
    repo_path: PathBuf,
    sources: Vec<ReviewSource>,
    inbox: Inbox,
    options: OpenOptions,
) -> Result<Option<Opened>, String> {
    let cancel = options.cancel.clone();
    if cancel.is_cancelled() {
        return Ok(None);
    }
    let inbox = inbox.scoped(&cancel);
    let labels: Vec<(String, String, bool)> = sources
        .iter()
        .filter(|source| source.included)
        .map(|source| {
            (
                source.id.clone(),
                source.label.clone(),
                matches!(source.kind, ReviewSourceKind::Stack { .. }),
            )
        })
        .collect();
    let request = session::OpenRequest {
        repo_path: repo_path.clone(),
        sources,
        first: options.first,
        series_views: options.series_views,
        max_layers: services.stack_limit().resolve_limit(),
        cancel: options.cancel,
        browse: options.browse,
    };
    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    // Opening a provider-backed review confirms remote state even when the local repository
    // and the registry's recent snapshot have not changed.
    let (data, registry) = (
        services.data(),
        services
            .providers()
            .with_stack_freshness(std::time::Duration::ZERO),
    );
    let work = services.blocking(move || {
        // Once the review is closed or reopened, the receiver is gone and the open stops.
        session::open(&data, &registry, &request, |event| {
            if sender.send(event).is_ok() {
                std::ops::ControlFlow::Continue(())
            } else {
                std::ops::ControlFlow::Break(())
            }
        })
        .map_err(|error| ProviderCallError::new(error.code(), error.to_string()))
    });
    let consume = async {
        let (stored_viewed, marked) = viewed_state(&services, &repo_path, &options.viewed).await;
        let mut streamer = Streamer {
            services: &services,
            repo_path: &repo_path,
            positions: labels
                .iter()
                .enumerate()
                .map(|(i, (id, _, _))| (id.as_str(), i))
                .collect(),
            labels: &labels,
            inbox: &inbox,
            stream: options.stream,
            stored_viewed,
            marked,
            known: Known::default(),
            stacks: Vec::new(),
            shown: false,
        };
        while let Some(event) = events.recv().await {
            if cancel.is_cancelled() {
                break;
            }
            streamer.handle(event).await;
        }
        streamer
    };
    let (result, streamer) = tokio::join!(work, consume);
    if cancel.is_cancelled() {
        return Ok(None);
    }
    result.map_err(|error| error.message)?;
    let answer = streamer.finish().await;
    if cancel.is_cancelled() {
        Ok(None)
    } else {
        answer
    }
}

/// What [`open`] made of the session's events so far, and where it pushes them.
struct Streamer<'a> {
    services: &'a ReviewServices,
    repo_path: &'a std::path::Path,
    labels: &'a [(String, String, bool)],
    positions: BTreeMap<&'a str, usize>,
    inbox: &'a Inbox,
    stream: bool,
    stored_viewed: Option<ReviewWorkspace>,
    marked: BTreeSet<String>,
    known: Known,
    /// Stacks reported before the first frame, pushed with it.
    stacks: Vec<session::StackNews>,
    /// Whether the first frame was pushed.
    shown: bool,
}

impl Streamer<'_> {
    async fn handle(&mut self, event: session::OpenEvent) {
        let live = self.shown && self.stream;
        match event {
            session::OpenEvent::Stage(stage) => {
                if self.stream && !self.shown {
                    self.inbox.push(Message::Stage(stage_text(&stage)));
                } else if self.stream {
                    self.inbox.push(Message::Filling(Some(stage_text(&stage))));
                }
            }
            session::OpenEvent::Stack(news) => {
                // Every stack seen is a version of each of its layers, kept in the version log.
                record_observed(self.services, self.repo_path, &news);
                if live {
                    self.inbox.push(Message::StackConfirmed(Box::new(news)));
                } else {
                    self.stacks.push(news);
                }
            }
            session::OpenEvent::CommitSeries(state) => {
                self.known
                    .commit_series
                    .insert(state.source_id.clone(), state.clone());
                if live {
                    self.inbox.push(Message::CommitSeries(state));
                }
            }
            session::OpenEvent::Pending(opened) => {
                if self.known.listed(&opened.source) {
                    return;
                }
                self.known.put(opened.clone(), true);
                if live {
                    self.arrived(opened, true).await;
                }
            }
            session::OpenEvent::Ready(opened) => {
                self.known.put(opened.clone(), false);
                if live {
                    self.arrived(opened, false).await;
                } else if self.stream {
                    self.first_frame().await;
                }
            }
            session::OpenEvent::Failed(diagnostic) => {
                let label = self
                    .labels
                    .iter()
                    .find(|(id, _, _)| *id == diagnostic.source_id)
                    .map_or(diagnostic.source_id.as_str(), |(_, label, _)| {
                        label.as_str()
                    });
                tracing::warn!(
                    repo = %self.repo_path.display(),
                    source = label,
                    severity = ?diagnostic.severity,
                    code = %diagnostic.code,
                    message = %diagnostic.message,
                    "review source failed to open",
                );
                self.known.forget(&diagnostic.source_id);
                if live {
                    self.inbox.push(Message::SourceFailed(diagnostic.clone()));
                }
                self.known.diagnostics.push(diagnostic);
            }
            session::OpenEvent::Done => {}
        }
    }

    /// Push the first frame: what is listed, and what is known to be loading.
    async fn first_frame(&mut self) {
        let mut opened = opened_from(
            self.services,
            self.repo_path,
            FrameSources {
                inputs: self.known.inputs(self.labels),
                diagnostics: self.known.diagnostics.clone(),
                commit_series: self.known.commit_series.clone(),
            },
            &self.marked,
            self.stored_viewed.clone(),
            false,
        )
        .await;
        opened.truncated = self.known.truncated(self.labels);
        self.inbox.push(Message::Opened(Box::new(opened)));
        for news in std::mem::take(&mut self.stacks) {
            self.inbox.push(Message::StackConfirmed(Box::new(news)));
        }
        self.shown = true;
    }

    /// Push a source that arrived after the first frame.
    async fn arrived(&self, opened: session::OpenedSource, pending: bool) {
        let truncated = truncation(self.labels, &opened);
        let input = document_input(self.labels, opened, pending);
        let fingerprints = if pending {
            None
        } else {
            fingerprints(
                self.services,
                self.repo_path,
                std::slice::from_ref(&input),
                &self.known.commit_series,
                &self.marked,
            )
            .await
            .pop()
        };
        self.inbox.push(Message::Arrived(Box::new(Arrived {
            position: position(self.labels, &input.source.source_id),
            group_position: self.known.group_position(&self.positions, &input.source),
            input,
            fingerprints,
            truncated,
        })));
    }

    /// End the open: when streamed, push the change token and answer `None`; else answer the
    /// whole review.
    async fn finish(self) -> Result<Option<Opened>, String> {
        if self.shown {
            let working_tree = self
                .known
                .sources
                .iter()
                .any(|(opened, _)| reads_working_tree(&opened.source));
            let token = token(self.services, self.repo_path, working_tree)
                .await
                .ok();
            self.inbox.push(Message::Filling(None));
            self.inbox.push(Message::Filled {
                token,
                working_tree,
            });
            return Ok(None);
        }
        if self.known.sources.is_empty() && self.known.diagnostics.is_empty() {
            return Err("the review opened no sources".to_owned());
        }
        let inputs = self.known.inputs(self.labels);
        let complete = !inputs.iter().any(|input| input.loading);
        let truncated = self.known.truncated(self.labels);
        let mut opened = opened_from(
            self.services,
            self.repo_path,
            FrameSources {
                inputs,
                diagnostics: self.known.diagnostics,
                commit_series: self.known.commit_series,
            },
            &self.marked,
            self.stored_viewed,
            complete,
        )
        .await;
        opened.truncated = truncated;
        opened.stacks = self.stacks;
        Ok(Some(opened))
    }
}

/// Record the versions of `news`'s layers in the version log, without waiting.
fn record_observed(
    services: &ReviewServices,
    repo_path: &std::path::Path,
    news: &session::StackNews,
) {
    let at_ms = news
        .confirmed_at
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|since| u64::try_from(since.as_millis()).ok())
        .unwrap_or(0);
    let versions = bcode_code_review::history::observed_versions(
        &news.provider,
        &news.repository,
        &news.stack,
        at_ms,
    );
    if versions.is_empty() {
        return;
    }
    let (services, repo_path) = (services.clone(), repo_path.to_path_buf());
    tokio::spawn(async move {
        let _: Result<bcode_code_review_models::RecordLayerVersionsResponse, _> = services
            .call(bcode_code_review_models::RecordLayerVersionsRequest {
                repo_path,
                versions,
            })
            .await;
    });
}

/// What an open reported so far: each source with whether it is only pending, and failures.
#[derive(Debug, Default)]
struct Known {
    commit_series: BTreeMap<String, session::CommitSeriesState>,
    sources: Vec<(session::OpenedSource, bool)>,
    diagnostics: Vec<ReviewSourceDiagnostic>,
}

impl Known {
    /// Whether the group `source` resolved to was listed (a pending placeholder never
    /// replaces it). Each part of a commit series is its own group.
    fn listed(&self, source: &ResolvedSource) -> bool {
        self.sources
            .iter()
            .any(|(opened, pending)| !pending && same_group(&opened.source, source))
    }

    fn put(&mut self, source: session::OpenedSource, pending: bool) {
        let existing = self
            .sources
            .iter_mut()
            .find(|(opened, _)| same_group(&opened.source, &source.source));
        if let Some(slot) = existing {
            *slot = (source, pending);
        } else {
            self.sources.push((source, pending));
        }
    }

    fn forget(&mut self, id: &str) {
        self.sources.retain(|(opened, _)| {
            let source = &opened.source;
            source.source_id != id
                && self
                    .commit_series
                    .get(&source.source_id)
                    .is_none_or(|state| state.selector(source) != id)
        });
    }

    fn group_position(&self, positions: &BTreeMap<&str, usize>, source: &ResolvedSource) -> usize {
        let order = |s: &ResolvedSource| {
            (
                positions
                    .get(s.source_id.as_str())
                    .copied()
                    .unwrap_or(usize::MAX),
                s.part.as_ref().map(|p| p.index),
            )
        };
        let target = order(source);
        self.sources
            .iter()
            .filter(|(opened, _)| order(&opened.source) < target)
            .count()
    }

    /// What every listed source cut to its file limit says, in workspace order.
    fn truncated(&self, labels: &[(String, String, bool)]) -> Vec<String> {
        let mut cut: Vec<(usize, String)> = self
            .sources
            .iter()
            .filter(|(_, pending)| !pending)
            .filter_map(|(source, _)| {
                truncation(labels, source)
                    .map(|text| (position(labels, &source.source.source_id), text))
            })
            .collect();
        cut.sort();
        cut.into_iter().map(|(_, text)| text).collect()
    }

    /// The sources as document groups, in workspace order.
    fn inputs(&self, labels: &[(String, String, bool)]) -> Vec<SourceInput> {
        let mut inputs: Vec<SourceInput> = self
            .sources
            .iter()
            .map(|(source, pending)| document_input(labels, source.clone(), *pending))
            .collect();
        inputs.sort_by_key(|input| {
            (
                position(labels, &input.source.source_id),
                input.source.part.as_ref().map(|p| p.index),
            )
        });
        inputs
    }
}

/// Whether `a` and `b` are the same document group: one source, and for a part of a commit
/// series the same member commit (a combined diff has no part).
fn same_group(a: &ResolvedSource, b: &ResolvedSource) -> bool {
    a.source_id == b.source_id
        && match (&a.part, &b.part) {
            (None, None) => true,
            (Some(_), Some(_)) => a.head == b.head,
            _ => false,
        }
}

/// Index of source `id` among the review's included sources.
fn position(labels: &[(String, String, bool)], id: &str) -> usize {
    labels
        .iter()
        .position(|(label, _, _)| label == id)
        .unwrap_or(usize::MAX)
}

/// What the loading screen says for `stage`.
fn stage_text(stage: &session::OpenStage) -> String {
    match stage {
        session::OpenStage::AskingProviders => "finding pull requests and stacks".to_owned(),
        session::OpenStage::OpeningFirst => "listing files".to_owned(),
        session::OpenStage::Confirming => "checking the stack with its provider".to_owned(),
        session::OpenStage::Listing { done, total } => {
            format!("listing files of every layer: {done} of {total}")
        }
    }
}

/// What `source` says when its listing was cut to its file limit.
fn truncation(labels: &[(String, String, bool)], source: &session::OpenedSource) -> Option<String> {
    let total = source.untruncated_entries?;
    let label = labels
        .iter()
        .find(|(id, _, _)| *id == source.source.source_id)
        .map_or(source.source.source_id.as_str(), |(_, label, _)| {
            label.as_str()
        });
    Some(bcode_code_review_models::listing_truncated_message(
        label,
        total,
        u32::try_from(source.entries.len()).unwrap_or(u32::MAX),
    ))
}

/// `source` as a document group.
fn document_input(
    labels: &[(String, String, bool)],
    source: session::OpenedSource,
    loading: bool,
) -> SourceInput {
    let (label, whole) = labels
        .iter()
        .find(|(id, _, _)| *id == source.source.source_id)
        .map_or_else(
            || (source.source.source_id.clone(), false),
            |(_, label, whole)| (label.clone(), *whole),
        );
    SourceInput {
        stack: source.stack.map(|stack| SourceStack { stack, whole }),
        source: source.source,
        label,
        entries: source.entries,
        loading,
    }
}

/// An unsaved review's stored viewed state, and every path a viewed mark names.
async fn viewed_state(
    services: &ReviewServices,
    repo_path: &std::path::Path,
    viewed: &ViewedInputs,
) -> (Option<ReviewWorkspace>, BTreeSet<String>) {
    let stored_viewed = match viewed.transient_scope.clone() {
        Some(workspace_id) => services
            .call(GetReviewWorkspaceRequest {
                repo_path: repo_path.display().to_string(),
                workspace_id,
            })
            .await
            .ok()
            .and_then(|response| response.workspace),
        None => None,
    };
    let mut marked = viewed.marked.clone();
    if let Some(stored) = &stored_viewed {
        marked.extend(
            bcode_code_review::viewed::effective_marks(stored)
                .into_iter()
                .map(|mark| mark.path)
                .chain(
                    stored
                        .group_viewed_marks
                        .values()
                        .flatten()
                        .map(|mark| mark.path.clone()),
                ),
        );
    }
    (stored_viewed, marked)
}

struct FrameSources {
    inputs: Vec<SourceInput>,
    diagnostics: Vec<ReviewSourceDiagnostic>,
    commit_series: BTreeMap<String, session::CommitSeriesState>,
}

/// An [`Opened`] with the change token and fingerprints for this frame's sources.
async fn opened_from(
    services: &ReviewServices,
    repo_path: &std::path::Path,
    sources: FrameSources,
    marked: &BTreeSet<String>,
    stored_viewed: Option<ReviewWorkspace>,
    complete: bool,
) -> Opened {
    let FrameSources {
        inputs,
        diagnostics,
        commit_series,
    } = sources;
    let working_tree = inputs.iter().any(|input| reads_working_tree(&input.source));
    let token = token(services, repo_path, working_tree).await.ok();
    let fingerprints = fingerprints(services, repo_path, &inputs, &commit_series, marked).await;
    Opened {
        commit_series,
        inputs,
        diagnostics,
        token,
        working_tree,
        fingerprints,
        stored_viewed,
        complete,
        truncated: Vec::new(),
        stacks: Vec::new(),
    }
}

/// Fingerprints of the files of `inputs` at or renamed from `marked` paths, at most
/// [`MAX_OPEN_FINGERPRINTS`], in requests of at most [`REVIEW_PATCH_IDS_MAX_PATHS`] paths. A
/// renamed file is asked for by both of its paths in one request.
async fn fingerprints(
    services: &ReviewServices,
    repo_path: &std::path::Path,
    inputs: &[SourceInput],
    commit_series: &BTreeMap<String, session::CommitSeriesState>,
    marked: &BTreeSet<String>,
) -> Vec<(String, ReviewPatchIdsResponse)> {
    let mut answers = Vec::new();
    if marked.is_empty() {
        return answers;
    }
    let mut budget = MAX_OPEN_FINGERPRINTS;
    for input in inputs {
        if input.source.mode == ResolvedSourceMode::Browse || budget == 0 {
            continue;
        }
        let mut chunks: Vec<Vec<String>> = vec![Vec::new()];
        for entry in &input.entries {
            if budget == 0 {
                break;
            }
            let old = entry.old_path.as_ref().filter(|old| **old != entry.path);
            let named = marked.contains(&entry.path) || old.is_some_and(|old| marked.contains(old));
            if !named || entry.has(ReviewIndexFlag::Binary) {
                continue;
            }
            let paths: Vec<String> = std::iter::once(entry.path.clone())
                .chain(old.cloned())
                .collect();
            if chunks
                .last()
                .is_some_and(|chunk| chunk.len() + paths.len() > REVIEW_PATCH_IDS_MAX_PATHS)
            {
                chunks.push(Vec::new());
            }
            if let Some(chunk) = chunks.last_mut() {
                chunk.extend(paths);
            }
            budget -= 1;
        }
        let mut merged = ReviewPatchIdsResponse::default();
        for paths in chunks.into_iter().filter(|paths| !paths.is_empty()) {
            let Ok(answer) = services
                .call(ReviewPatchIdsRequest {
                    repo_path: repo_path.display().to_string(),
                    base: input.source.base.clone(),
                    head: input.source.head.clone(),
                    paths,
                })
                .await
            else {
                continue;
            };
            merged.patch_ids.extend(answer.patch_ids);
            merged.content_ids.extend(answer.content_ids);
        }
        if !merged.patch_ids.is_empty() || !merged.content_ids.is_empty() {
            let selector = commit_series.get(&input.source.source_id).map_or_else(
                || input.source.source_id.clone(),
                |state| state.selector(&input.source),
            );
            answers.push((selector, merged));
        }
    }
    answers
}

const fn reads_working_tree(source: &ResolvedSource) -> bool {
    matches!(source.head, RevisionRef::WorkingTree)
        || matches!(source.base, RevisionRef::WorkingTree)
}

/// Take the repository's change token.
///
/// # Errors
///
/// Returns the service error message.
pub async fn token(
    services: &ReviewServices,
    repo_path: &std::path::Path,
    include_working_tree: bool,
) -> Result<String, String> {
    let response: ReviewSourcesTokenResponse = services
        .call(ReviewSourcesTokenRequest {
            repo_path: repo_path.display().to_string(),
            include_working_tree,
        })
        .await
        .map_err(|error| error.message)?;
    Ok(response.token)
}

/// Save the whole record `workspace` with `workspace-update`, replacing the stored one.
///
/// # Errors
///
/// Returns the service error message.
pub async fn save_workspace(
    services: ReviewServices,
    workspace: bcode_code_review_models::ReviewWorkspace,
) -> Result<(), String> {
    services
        .call(bcode_code_review_models::UpdateReviewWorkspaceRequest {
            repo_path: workspace.repo_root.clone(),
            workspace,
            base: None,
        })
        .await
        .map_err(|error| error.message)?;
    Ok(())
}

/// The record an unsaved review's viewed state is stored in: its viewed files and marks and its
/// dismissed notices under its transient scope id, without other presentation or review-pass
/// state.
#[must_use]
pub fn transient_viewed_record(
    transient: &bcode_code_review_models::ReviewWorkspace,
) -> bcode_code_review_models::ReviewWorkspace {
    bcode_code_review_models::ReviewWorkspace {
        id: bcode_code_review::scope::annotation_workspace_id(transient),
        title: transient.title.clone(),
        repo_root: transient.repo_root.clone(),
        sources: transient.sources.clone(),
        created_at_ms: None,
        updated_at_ms: None,
        viewed_files: transient.viewed_files.clone(),
        archived_at_ms: None,
        group_viewed_marks: transient.group_viewed_marks.clone(),
        viewed_marks: transient.viewed_marks.clone(),
        viewed_threads: transient.viewed_threads.clone(),
        reviewed_revisions: std::collections::BTreeMap::new(),
        // Only what an unsaved review remembers besides its viewed files: dismissed notices.
        presentation: transient
            .presentation
            .as_ref()
            .filter(|state| !state.dismissed_notices.is_empty())
            .map(|state| bcode_code_review_models::ReviewPresentationState {
                dismissed_notices: state.dismissed_notices.clone(),
                ..Default::default()
            }),
        stack_snapshots: Vec::new(),
    }
}

/// Save a transient review as a durable workspace and return the record written.
///
/// The workspace is created with the same title and sources and gets the whole local record
/// (viewed, presentation, reviewed-revision and stack state); the drafts, AI exchanges,
/// suggestions, and guided-review guides move into its scope.
///
/// # Errors
///
/// Returns the first failing call's message; the review created and what moved before it stay.
pub async fn save_as(
    services: ReviewServices,
    transient: bcode_code_review_models::ReviewWorkspace,
    notes: super::notes::LoadedNotes,
) -> Result<bcode_code_review_models::ReviewWorkspace, String> {
    let created: bcode_code_review_models::CreateReviewWorkspaceResponse = services
        .call(bcode_code_review_models::CreateReviewWorkspaceRequest {
            repo_path: transient.repo_root.clone(),
            title: Some(transient.title.clone()),
            sources: transient.sources.clone(),
            presentation: None,
        })
        .await
        .map_err(|error| error.message)?;
    let workspace = bcode_code_review_models::ReviewWorkspace {
        id: created.workspace.id,
        repo_root: created.workspace.repo_root,
        created_at_ms: created.workspace.created_at_ms,
        updated_at_ms: created.workspace.updated_at_ms,
        archived_at_ms: None,
        ..transient.clone()
    };
    let written: bcode_code_review_models::UpdateReviewWorkspaceResponse = services
        .call(bcode_code_review_models::UpdateReviewWorkspaceRequest {
            repo_path: workspace.repo_root.clone(),
            workspace,
            base: None,
        })
        .await
        .map_err(|error| error.message)?;
    let workspace = written.workspace;
    // The viewed state moves with the review, like its notes.
    let mut left = transient_viewed_record(&transient);
    left.viewed_files.clear();
    left.group_viewed_marks.clear();
    left.viewed_marks.clear();
    left.viewed_threads.clear();
    save_workspace(services.clone(), left).await?;
    let (from, to) = (
        super::notes::NoteScope::for_workspace(&transient),
        super::notes::NoteScope::for_workspace(&workspace),
    );
    let drafts = notes.drafts.clone();
    let moved =
        super::notes::move_drafts(services.clone(), from.clone(), to.clone(), notes.drafts).await?;
    super::notes::copy_publish_records(&services, &from, &workspace, &drafts, &moved).await?;
    // Questions asked from a moved thread name it by its id in the saved review.
    let mut exchanges = notes.exchanges;
    for exchange in &mut exchanges {
        if let Some(thread) = exchange
            .thread_id
            .as_ref()
            .and_then(|thread| moved.get(thread))
        {
            exchange.thread_id = Some(thread.clone());
        }
    }
    if let (Some(from_scope), Some(to_scope)) = (from.scope.clone(), to.scope.clone()) {
        let _: bcode_code_review_models::RekeyReviewGuidesResponse = services
            .call(bcode_code_review_models::RekeyReviewGuidesRequest {
                repo_path: std::path::PathBuf::from(&workspace.repo_root),
                from: from_scope,
                to: to_scope,
            })
            .await
            .map_err(|error| error.message)?;
    }
    super::notes::move_agent_notes(services, from, to, exchanges, notes.suggestions).await?;
    Ok(workspace)
}

/// Serve one document need.
pub async fn serve_need(services: ReviewServices, need: DocumentNeed) -> (Ticket, NeedResult) {
    let ticket = need.ticket();
    let result = match need {
        DocumentNeed::Hunks { request, .. } => services
            .call(request)
            .await
            .map(|response| NeedResult::Hunks(Box::new(response))),
        DocumentNeed::BlobLines { request, .. } => services
            .call(request)
            .await
            .map(|response| NeedResult::BlobLines(Box::new(response))),
        DocumentNeed::Attribution { request, .. } => services
            .call(request)
            .await
            .map(|response| NeedResult::Attribution(Box::new(response))),
        DocumentNeed::Marks { request, .. } => services
            .call(request)
            .await
            .map(|response| NeedResult::Marks(Box::new(response))),
        DocumentNeed::WorktreeMarks { request, .. } => services
            .call(request)
            .await
            .map(|response| NeedResult::WorktreeMarks(Box::new(response))),
    };
    (
        ticket,
        result.unwrap_or_else(|error| NeedResult::Failed(error.message)),
    )
}

/// Read a whole blob as text in bounded chunks. Returns `None` when the blob is binary, has
/// more than `max_lines` lines or `max_bytes` bytes, or cannot be read.
pub async fn read_blob_text(
    services: ReviewServices,
    repo_path: PathBuf,
    selector: ReviewBlobSelector,
    max_lines: u32,
    max_bytes: usize,
) -> Option<String> {
    let mut text = String::new();
    let mut start = 1;
    loop {
        let chunk: ReviewBlobLinesResponse = services
            .call(ReviewBlobLinesRequest {
                repo_path: repo_path.display().to_string(),
                blob: selector.clone(),
                start_line: start,
                count: REVIEW_BLOB_LINES_MAX_COUNT,
            })
            .await
            .ok()?;
        if chunk.binary || chunk.total_lines > max_lines {
            return None;
        }
        let returned = u32::try_from(chunk.lines.len()).unwrap_or(u32::MAX);
        for line in chunk.lines {
            text.push_str(&line);
            text.push('\n');
        }
        if text.len() > max_bytes {
            return None;
        }
        start = start.saturating_add(returned);
        if returned == 0 || start > chunk.total_lines {
            return Some(text);
        }
    }
}
