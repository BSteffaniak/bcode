//! An in-process review-source provider over a fixture repository, for app tests.
//!
//! It serves four open pull requests chained into one stack: #100 (`fixture/base` ← `main`),
//! then #101..#103 for the fixture's stacked branches. Review is requested from me on #102.
//! "Fetching" resolves the local branches, so no network is used.

use super::fixture::{BASE_BRANCH, HEAD_BRANCH, STACK_BRANCHES};
use crate::provider::ProviderCallError;
use bcode_code_review_models::review_source_contract::{self as contract, client as source};
use bcode_code_review_models::{
    PullRequestSummary, REVIEW_SOURCE_ERROR_PULL_NOT_FOUND, ReviewPullFetchResult,
    ReviewSourceBatchCapabilities, ReviewSourceCapabilities, ReviewSourceProviderManifest,
    ReviewSourcePullFetchRequest, ReviewSourcePullsGetRequest, ReviewSourcePullsGetResponse,
    ReviewSourcePullsListRequest, ReviewSourcePullsListResponse, ReviewSourceStackResolveRequest,
    ReviewSourceStackResolveResponse, ReviewStack, ReviewStackLayer,
};
use bcode_code_review_provider::{TypedServiceEndpoint as _, serve};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

/// Plugin id of the fake provider.
pub const FAKE_PLUGIN: &str = "test.fake_review_source";
/// Provider id stored in its source kinds.
pub const FAKE_PROVIDER: &str = "fake";
/// Repository identifier it answers for.
pub const FAKE_REPOSITORY: &str = "octo/fixture";
/// Another repository it answers for when a pull request's address names it; its pull requests
/// have the numbers of [`FAKE_REPOSITORY`]'s.
pub const FAKE_OTHER_REPOSITORY: &str = "other/project";
/// The name [`FAKE_REPOSITORY`] had before it was renamed, which its addresses may still have.
pub const FAKE_OLD_REPOSITORY: &str = "octo/former";
/// Pull request numbers, bottom of the stack first.
pub const FAKE_PULLS: [u64; 4] = [100, 101, 102, 103];
/// The pull request requesting my review.
pub const FAKE_REQUESTED: u64 = 102;

/// The fake provider.
#[derive(Debug)]
pub struct FakeProvider {
    repo: PathBuf,
    pulls_error: Option<ProviderCallError>,
    unlisted: Vec<u64>,
    closed: Mutex<Vec<u64>>,
    calls: Mutex<Vec<String>>,
    loses_answers: std::sync::atomic::AtomicBool,
    ignores_addresses: bool,
    moved_heads: Mutex<std::collections::BTreeMap<u64, String>>,
    moves_after_review: Mutex<Option<(u64, String)>>,
    conversation: Option<Mutex<FakeConversation>>,
    batch_fetch: bool,
}

/// Conversations the fake serves: kept in memory and changed by the write operations, the
/// viewer being `me`.
#[derive(Debug, Default)]
struct FakeConversation {
    capabilities: bcode_code_review_models::ConversationCapabilities,
    activities: std::collections::BTreeMap<u64, bcode_code_review_models::PullActivity>,
    submitted: Vec<bcode_code_review_models::ReviewSubmitRequest>,
    next_id: u64,
}

impl FakeConversation {
    fn comment(&mut self, body: String) -> bcode_code_review_models::RemoteComment {
        self.next_id += 1;
        bcode_code_review_models::RemoteComment {
            id: format!("posted-{}", self.next_id),
            author: bcode_code_review_models::Participant {
                login: "me".to_owned(),
                is_viewer: true,
                ..Default::default()
            },
            body,
            created_at_ms: Some(2_000_000_000_000 + self.next_id),
            updated_at_ms: None,
            url: None,
            review_id: None,
        }
    }

    fn activity(&mut self, number: u64) -> &mut bcode_code_review_models::PullActivity {
        self.activities
            .entry(number)
            .or_insert_with(|| bcode_code_review_models::PullActivity {
                number,
                title: format!("Layer {number}"),
                head_oid: String::new(),
                state: bcode_code_review_models::PullState::Open,
                author: None,
                description: String::new(),
                url: None,
                decision: None,
                reviews: Vec::new(),
                requested: Vec::new(),
                threads: Vec::new(),
                comments: Vec::new(),
                checks: bcode_code_review_models::Checks::default(),
                viewer: bcode_code_review_models::ViewerAbilities::default(),
                updated_at_ms: None,
            })
    }

    fn thread(
        &mut self,
        number: u64,
        thread_id: &str,
    ) -> &mut bcode_code_review_models::RemoteThread {
        self.activity(number)
            .threads
            .iter_mut()
            .find(|thread| thread.id == thread_id)
            .expect("known thread")
    }

    /// Preview or submit a review: a submitted one posts its held replies and records its
    /// verdict as the viewer's review.
    fn review(&mut self, operation: &str, payload: &[u8]) -> Vec<u8> {
        use bcode_code_review_models as models;
        let encode = |value: serde_json::Value| serde_json::to_vec(&value).expect("encodes");
        let request: models::ReviewSubmitRequest =
            serde_json::from_slice(payload).expect("review request");
        if operation == contract::OP_REVIEW_PREVIEW.as_str() {
            let comments = request
                .bundle
                .as_ref()
                .map_or(0, |bundle| bundle.threads.len());
            return encode(
                serde_json::to_value(models::ReviewPreviewResponse {
                    preview: format!(
                        "{:?} on #{}: {comments} comments, {} replies",
                        request.verdict,
                        request.pull.number,
                        request.replies.len()
                    ),
                    unplaced: 0,
                })
                .expect("preview"),
            );
        }
        for reply in &request.replies {
            let comment = self.comment(reply.body.clone());
            self.thread(request.pull.number, &reply.thread_id)
                .comments
                .push(comment);
        }
        let review = self.comment(request.body.clone());
        self.activity(request.pull.number)
            .reviews
            .push(models::PullReview {
                id: review.id,
                author: review.author,
                state: match request.verdict {
                    models::ReviewVerdict::Approve => models::ReviewState::Approved,
                    models::ReviewVerdict::RequestChanges => models::ReviewState::ChangesRequested,
                    models::ReviewVerdict::Comment => models::ReviewState::Commented,
                },
                body: request.body.clone(),
                at_ms: review.created_at_ms,
                commit_oid: request.head_oid.clone(),
                url: None,
            });
        let number = request.pull.number;
        self.submitted.push(request);
        encode(
            serde_json::to_value(models::ReviewSubmitResponse {
                url: Some(format!(
                    "https://example.com/{FAKE_REPOSITORY}/pull/{number}"
                )),
                message: format!("Reviewed #{number}"),
            })
            .expect("submit"),
        )
    }

    fn answer(
        &mut self,
        operation: &str,
        payload: &[u8],
        heads: &std::collections::BTreeMap<u64, String>,
    ) -> Vec<u8> {
        use bcode_code_review_models as models;
        let encode = |value: serde_json::Value| serde_json::to_vec(&value).expect("encodes");
        if operation == contract::OP_PULLS_ACTIVITY.as_str() {
            {
                let request: models::ReviewSourcePullsActivityRequest =
                    serde_json::from_slice(payload).expect("activity request");
                let activities = request
                    .numbers
                    .iter()
                    .map(|number| {
                        let mut activity = self.activity(*number).clone();
                        if activity.head_oid.is_empty() {
                            activity.head_oid = heads.get(number).cloned().unwrap_or_default();
                        }
                        activity
                    })
                    .collect();
                encode(
                    serde_json::to_value(models::ReviewSourcePullsActivityResponse {
                        repository: FAKE_REPOSITORY.to_owned(),
                        activities,
                    })
                    .expect("activity"),
                )
            }
        } else if operation == contract::OP_THREAD_REPLY.as_str() {
            {
                let request: models::ThreadReplyRequest =
                    serde_json::from_slice(payload).expect("reply request");
                let comment = self.comment(request.body);
                self.thread(request.pull.number, &request.thread_id)
                    .comments
                    .push(comment.clone());
                encode(
                    serde_json::to_value(models::CommentPostedResponse { comment }).expect("reply"),
                )
            }
        } else if operation == contract::OP_THREAD_RESOLVE.as_str() {
            {
                let request: models::ThreadResolveRequest =
                    serde_json::from_slice(payload).expect("resolve request");
                self.thread(request.pull.number, &request.thread_id)
                    .resolved = request.resolved;
                encode(
                    serde_json::to_value(models::ThreadResolveResponse {
                        resolved: request.resolved,
                    })
                    .expect("resolve"),
                )
            }
        } else if operation == contract::OP_COMMENT_POST.as_str() {
            {
                let request: models::CommentPostRequest =
                    serde_json::from_slice(payload).expect("comment request");
                let comment = self.comment(request.body);
                self.activity(request.pull.number)
                    .comments
                    .push(comment.clone());
                encode(
                    serde_json::to_value(models::CommentPostedResponse { comment })
                        .expect("comment"),
                )
            }
        } else {
            self.review(operation, payload)
        }
    }
}

impl FakeProvider {
    /// The conversation operations it serves.
    fn conversation_capabilities(&self) -> bcode_code_review_models::ConversationCapabilities {
        self.conversation.as_ref().map_or_default(|conversation| {
            conversation
                .lock()
                .expect("conversation lock")
                .capabilities
                .clone()
        })
    }

    /// Serve pull request conversations with `capabilities` (each pull request starts with an
    /// empty one; see [`Self::set_activity`]).
    #[must_use]
    pub fn with_conversation(
        mut self,
        capabilities: bcode_code_review_models::ConversationCapabilities,
    ) -> Self {
        self.conversation = Some(Mutex::new(FakeConversation {
            capabilities,
            ..FakeConversation::default()
        }));
        self
    }

    /// Replace a pull request's conversation (its head is the branch's current commit when
    /// empty).
    ///
    /// # Panics
    ///
    /// Panics without [`Self::with_conversation`] or when the lock is poisoned.
    pub fn set_activity(&self, activity: bcode_code_review_models::PullActivity) {
        self.conversation
            .as_ref()
            .expect("with_conversation")
            .lock()
            .expect("conversation lock")
            .activities
            .insert(activity.number, activity);
    }

    /// A pull request's conversation as the fake holds it now.
    ///
    /// # Panics
    ///
    /// Panics without [`Self::with_conversation`] or when the lock is poisoned.
    #[must_use]
    pub fn activity(&self, number: u64) -> Option<bcode_code_review_models::PullActivity> {
        self.conversation
            .as_ref()
            .expect("with_conversation")
            .lock()
            .expect("conversation lock")
            .activities
            .get(&number)
            .cloned()
    }

    /// Reviews submitted so far.
    ///
    /// # Panics
    ///
    /// Panics without [`Self::with_conversation`] or when the lock is poisoned.
    #[must_use]
    pub fn submitted(&self) -> Vec<bcode_code_review_models::ReviewSubmitRequest> {
        self.conversation
            .as_ref()
            .expect("with_conversation")
            .lock()
            .expect("conversation lock")
            .submitted
            .clone()
    }

    /// From now on, make the changes to conversations that are asked for, but fail as if the
    /// answers were lost.
    pub fn lose_answers(&self) {
        self.loses_answers
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Answer a conversation operation, `None` when `operation` is not one.
    fn converse(
        &self,
        operation: &str,
        payload: &[u8],
    ) -> Option<Result<Vec<u8>, ProviderCallError>> {
        let conversation = self.conversation.as_ref()?;
        let known = [
            contract::OP_PULLS_ACTIVITY,
            contract::OP_THREAD_REPLY,
            contract::OP_THREAD_RESOLVE,
            contract::OP_COMMENT_POST,
            contract::OP_REVIEW_PREVIEW,
            contract::OP_REVIEW_SUBMIT,
        ];
        if !known.iter().any(|known| known.as_str() == operation) {
            return None;
        }
        self.calls
            .lock()
            .expect("calls lock")
            .push(operation.to_owned());
        let heads: std::collections::BTreeMap<u64, String> = self
            .summaries()
            .into_iter()
            .map(|pull| (pull.number, pull.head_oid))
            .collect();
        if operation == contract::OP_REVIEW_SUBMIT.as_str()
            && let Some(refused) = self.refuses(payload, &heads)
        {
            return Some(Err(refused));
        }
        let answer = conversation
            .lock()
            .expect("conversation lock")
            .answer(operation, payload, &heads);
        if operation == contract::OP_REVIEW_SUBMIT.as_str() {
            let moves = self.moves_after_review.lock().expect("heads lock").take();
            if let Some((number, head)) = moves {
                self.move_head(number, &head);
            }
        }
        let changes = operation != contract::OP_PULLS_ACTIVITY.as_str()
            && operation != contract::OP_REVIEW_PREVIEW.as_str();
        if changes
            && self
                .loses_answers
                .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Some(Err(ProviderCallError {
                code: bcode_code_review_models::REVIEW_SOURCE_ERROR_OUTCOME_UNKNOWN.to_owned(),
                message: "the result is unknown".to_owned(),
            }));
        }
        Some(Ok(answer))
    }

    /// A provider for the fixture at `repo`.
    #[must_use]
    pub fn new(repo: &Path) -> Self {
        Self {
            repo: repo.to_path_buf(),
            pulls_error: None,
            unlisted: Vec::new(),
            closed: Mutex::default(),
            calls: Mutex::default(),
            loses_answers: false.into(),
            ignores_addresses: false,
            moved_heads: Mutex::default(),
            moves_after_review: Mutex::default(),
            conversation: None,
            batch_fetch: false,
        }
    }

    /// Advertise and serve batched `pulls_fetch` (enabling `quick_layer` on cold stack opens, as
    /// GitHub's provider does).
    #[must_use]
    pub const fn with_batch_fetch(mut self) -> Self {
        self.batch_fetch = true;
        self
    }

    /// Read only the number of a pull request's address, as a provider that knows a single
    /// repository may.
    #[must_use]
    pub const fn ignoring_addresses(mut self) -> Self {
        self.ignores_addresses = true;
        self
    }

    /// Somebody pushed: from now on pull request `number`'s head is `head` where it is asked for by
    /// number and where reviews are submitted, whatever the branch is.
    ///
    /// # Panics
    ///
    /// Panics when the lock is poisoned.
    pub fn move_head(&self, number: u64, head: &str) {
        self.moved_heads
            .lock()
            .expect("heads lock")
            .insert(number, head.to_owned());
    }

    /// Somebody pushes meanwhile: [`Self::move_head`] once the next review is submitted.
    ///
    /// # Panics
    ///
    /// Panics when the lock is poisoned.
    pub fn move_head_after_a_review(&self, number: u64, head: &str) {
        *self.moves_after_review.lock().expect("heads lock") = Some((number, head.to_owned()));
    }

    /// Why a review is refused: its pull request moved and it does not accept that, or its lines are
    /// on no known commit and may not go into the body.
    fn refuses(
        &self,
        payload: &[u8],
        heads: &std::collections::BTreeMap<u64, String>,
    ) -> Option<ProviderCallError> {
        let request: bcode_code_review_models::ReviewSubmitRequest =
            serde_json::from_slice(payload).expect("review request");
        let lines = request.bundle.iter().flat_map(|bundle| &bundle.threads);
        if request.head_oid.is_none() && !request.unplaced_into_body && lines.count() > 0 {
            return Some(ProviderCallError {
                code: bcode_code_review_models::REVIEW_SOURCE_ERROR_UNPLACED.to_owned(),
                message: "1 comment cannot be placed on the diff".to_owned(),
            });
        }
        let reviewed = request.head_oid.as_ref()?;
        let moved = self
            .moved_heads
            .lock()
            .expect("heads lock")
            .get(&request.pull.number)
            .cloned();
        let head = moved.as_ref().or_else(|| heads.get(&request.pull.number))?;
        (reviewed != head && !request.moved_head_accepted).then(|| ProviderCallError {
            code: bcode_code_review_models::REVIEW_SOURCE_ERROR_STALE.to_owned(),
            message: format!("the review is of {reviewed}, the pull request is at {head}"),
        })
    }

    /// Fail every pull request listing with `code` (for example `unauthenticated`).
    #[must_use]
    pub fn failing_pulls(mut self, code: &str, message: &str) -> Self {
        self.pulls_error = Some(ProviderCallError {
            code: code.to_owned(),
            message: message.to_owned(),
        });
        self
    }

    /// Leave `numbers` out of the recent listing, as a busy repository's older pull requests
    /// are; a lookup by number or head branch still finds them.
    #[must_use]
    pub fn unlisted(mut self, numbers: &[u64]) -> Self {
        self.unlisted = numbers.to_vec();
        self
    }

    /// Close pull request `number` from now on: it leaves listings and the stack.
    ///
    /// # Panics
    ///
    /// Panics when the lock is poisoned.
    pub fn close(&self, number: u64) {
        self.closed.lock().expect("closed lock").push(number);
    }

    /// Open pull request `number` again after [`Self::close`].
    ///
    /// # Panics
    ///
    /// Panics when the lock is poisoned.
    pub fn reopen(&self, number: u64) {
        self.closed
            .lock()
            .expect("closed lock")
            .retain(|closed| *closed != number);
    }

    /// Answer `pulls-get`: the open pull requests among the requested numbers.
    fn get(&self, operation: &str, payload: &[u8]) -> Vec<u8> {
        self.calls
            .lock()
            .expect("calls lock")
            .push(operation.to_owned());
        let request: ReviewSourcePullsGetRequest =
            serde_json::from_slice(payload).expect("get request");
        let mut open = self.summaries();
        let moved = self.moved_heads.lock().expect("heads lock").clone();
        for pull in &mut open {
            if let Some(head) = moved.get(&pull.number) {
                pull.head_oid.clone_from(head);
            }
        }
        let (pulls, not_open): (Vec<_>, Vec<_>) = request
            .numbers
            .iter()
            .map(|number| {
                open.iter()
                    .find(|pull| pull.number == *number)
                    .ok_or(*number)
            })
            .partition(Result::is_ok);
        let children = request
            .children_of
            .iter()
            .map(|branch| {
                let on: Vec<PullRequestSummary> = open
                    .iter()
                    .filter(|pull| pull.base_branch == *branch)
                    .cloned()
                    .collect();
                (branch.clone(), on)
            })
            .collect();
        serde_json::to_vec(&ReviewSourcePullsGetResponse {
            repository: FAKE_REPOSITORY.to_owned(),
            pulls: pulls.into_iter().flatten().cloned().collect(),
            not_open: not_open.into_iter().filter_map(Result::err).collect(),
            children,
        })
        .expect("encodes")
    }

    /// Answer `pulls-list`: the recent list (without [`Self::unlisted`] pull
    /// requests), or the pull requests a `query` names.
    fn pulls(&self, operation: &str, payload: &[u8]) -> Result<Vec<u8>, ProviderCallError> {
        let record = |entry: String| self.calls.lock().expect("calls lock").push(entry);
        record(operation.to_owned());
        if let Some(error) = &self.pulls_error {
            return Err(error.clone());
        }
        let request: ReviewSourcePullsListRequest =
            serde_json::from_slice(payload).expect("pulls request");
        let mut pulls = self.summaries();
        let address = request
            .query
            .as_deref()
            .and_then(crate::pull_address::PullAddress::parse);
        if let Some(address) = address {
            record(format!("{operation} {address}"));
            let renamed = address.repository == FAKE_OLD_REPOSITORY;
            let repository = if !self.ignores_addresses
                && !renamed
                && address.repository != FAKE_REPOSITORY
            {
                let served = request.repository.is_none()
                    && address.host == "example.com"
                    && address.repository == FAKE_OTHER_REPOSITORY;
                if !served {
                    return Err(ProviderCallError {
                        code: bcode_code_review_models::REVIEW_SOURCE_ERROR_UNSUPPORTED_REPOSITORY
                            .to_owned(),
                        message: format!("{address} is not a pull request of {FAKE_REPOSITORY}"),
                    });
                }
                FAKE_OTHER_REPOSITORY
            } else {
                FAKE_REPOSITORY
            };
            pulls.retain(|pull| pull.number == address.number);
            for pull in &mut pulls {
                pull.url = Some(format!(
                    "https://example.com/{repository}/pull/{}",
                    pull.number
                ));
            }
            return Ok(serde_json::to_vec(&ReviewSourcePullsListResponse {
                repository: repository.to_owned(),
                asked_as: renamed.then(|| FAKE_OLD_REPOSITORY.to_owned()),
                default_branch: Some(BASE_BRANCH.to_owned()),
                pulls,
            })
            .expect("encodes"));
        }
        match request.query.as_deref() {
            Some(query) => {
                record(format!("{operation} {query}"));
                let number = query.strip_prefix('#').unwrap_or(query).parse::<u64>().ok();
                pulls.retain(|pull| Some(pull.number) == number || pull.head_branch == query);
            }
            None => pulls.retain(|pull| !self.unlisted.contains(&pull.number)),
        }
        pulls.sort_by_key(|pull| !pull.review_requested_from_me);
        Ok(serde_json::to_vec(&ReviewSourcePullsListResponse {
            repository: FAKE_REPOSITORY.to_owned(),
            asked_as: None,
            default_branch: Some(BASE_BRANCH.to_owned()),
            pulls,
        })
        .expect("encodes"))
    }

    /// Operations asked for so far, some with a detail (such as `operation #number`).
    ///
    /// # Panics
    ///
    /// Panics when the lock is poisoned.
    #[must_use]
    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().expect("calls lock").clone()
    }

    /// The fixture's pull requests, with the commits their branches point at, as a forge reports
    /// them.
    fn summaries(&self) -> Vec<PullRequestSummary> {
        let closed = self.closed.lock().expect("closed lock").clone();
        let branches = [
            (BASE_BRANCH, HEAD_BRANCH),
            (HEAD_BRANCH, STACK_BRANCHES[0]),
            (STACK_BRANCHES[0], STACK_BRANCHES[1]),
            (STACK_BRANCHES[1], STACK_BRANCHES[2]),
        ];
        FAKE_PULLS
            .iter()
            .zip(branches)
            .map(|(number, (base, head))| PullRequestSummary {
                number: *number,
                title: format!("Layer {number}"),
                author: Some("octocat".to_owned()),
                base_branch: base.to_owned(),
                head_branch: head.to_owned(),
                head_oid: self.rev_parse(head),
                base_oid: Some(self.rev_parse(base)),
                review_requested_from_me: *number == FAKE_REQUESTED,
                draft: false,
                updated: None,
                url: Some(format!(
                    "https://example.com/{FAKE_REPOSITORY}/pull/{number}"
                )),
            })
            .filter(|pull| !closed.contains(&pull.number))
            .collect()
    }

    fn rev_parse(&self, rev: &str) -> String {
        let output = Command::new("git")
            .args(["rev-parse", "--verify", rev])
            .current_dir(&self.repo)
            .output()
            .expect("git");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// A stack of the fake's pull requests, rooted at the base branch.
    fn stack(&self, operation: &str, payload: &[u8]) -> Result<Vec<u8>, ProviderCallError> {
        let encode = |value: serde_json::Value| Ok(serde_json::to_vec(&value).expect("encodes"));
        let record = |call: String| self.calls.lock().expect("calls lock").push(call);
        let request: ReviewSourceStackResolveRequest =
            serde_json::from_slice(payload).expect("stack request");
        // A walk the caller no longer wants stops, as GitHub's does between requests.
        if crate::provider::cancelled() {
            record(format!("{operation} cancelled"));
            return Err(ProviderCallError {
                code: bcode_code_review_models::REVIEW_SOURCE_ERROR_CANCELLED.to_owned(),
                message: "cancelled".to_owned(),
            });
        }
        record(format!("{operation} #{}", request.number));
        if !FAKE_PULLS.contains(&request.number) {
            return Err(ProviderCallError {
                code: REVIEW_SOURCE_ERROR_PULL_NOT_FOUND.to_owned(),
                message: format!("no pull request #{}", request.number),
            });
        }
        let layers = self
            .summaries()
            .into_iter()
            .enumerate()
            .map(|(index, pull)| ReviewStackLayer {
                pull,
                parent: index.checked_sub(1).map(|below| FAKE_PULLS[below]),
            })
            .collect();
        encode(
            serde_json::to_value(ReviewSourceStackResolveResponse {
                repository: request
                    .repository
                    .unwrap_or_else(|| FAKE_REPOSITORY.to_owned()),
                stack: ReviewStack {
                    trunk: BASE_BRANCH.to_owned(),
                    rooted_at_default_branch: true,
                    layers,
                    requested: request.number,
                    siblings: Vec::new(),
                    warnings: Vec::new(),
                },
            })
            .expect("stack"),
        )
    }

    /// A watch: waits as a forge's does, until something changes (nothing does here), the wait
    /// runs out, or the caller cancels.
    fn watch(&self, operation: &str, payload: &[u8]) -> Result<Vec<u8>, ProviderCallError> {
        let request: bcode_code_review_models::ReviewSourcePullsWatchRequest =
            serde_json::from_slice(payload).expect("watch request");
        let record = |call: String| self.calls.lock().expect("calls lock").push(call);
        record(operation.to_owned());
        let deadline =
            std::time::Instant::now() + std::time::Duration::from_millis(request.wait_ms);
        while std::time::Instant::now() < deadline {
            if crate::provider::cancelled() {
                record(format!("{operation} cancelled"));
                return Err(ProviderCallError {
                    code: bcode_code_review_models::REVIEW_SOURCE_ERROR_CANCELLED.to_owned(),
                    message: "cancelled".to_owned(),
                });
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        Ok(
            serde_json::to_vec(&bcode_code_review_models::ReviewSourcePullsWatchResponse {
                changed: Vec::new(),
                cursor: request.cursor.unwrap_or_default(),
            })
            .expect("encodes"),
        )
    }

    /// Answer one provider operation.
    ///
    /// # Errors
    ///
    /// The configured listing failure, or `pull_not_found` for unknown numbers.
    ///
    /// # Panics
    ///
    /// Panics when a request does not decode or the lock is poisoned.
    pub fn answer(&self, operation: &str, frame: &[u8]) -> Result<Vec<u8>, ProviderCallError> {
        answer_frame(operation, frame, |json| self.answer_json(operation, json))
    }

    /// The fake as a provider called through `review-source/v1`'s checked frames.
    ///
    /// # Panics
    ///
    /// Panics when the manifest call fails.
    #[must_use]
    pub fn remote(self: &std::sync::Arc<Self>) -> crate::provider::RemoteReviewSource {
        let served = std::sync::Arc::clone(self);
        remote_source(Box::new(move |operation, frame| {
            served.answer(operation, &frame)
        }))
    }

    /// Answer one provider operation with its JSON request.
    fn answer_json(&self, operation: &str, payload: &[u8]) -> Result<Vec<u8>, ProviderCallError> {
        if let Some(answer) = self.converse(operation, payload) {
            return answer;
        }
        let encode = |value: serde_json::Value| Ok(serde_json::to_vec(&value).expect("encodes"));
        let record = |call: String| self.calls.lock().expect("calls lock").push(call);
        if operation == contract::OP_MANIFEST.as_str() {
            {
                record(operation.to_owned());
                encode(
                    serde_json::to_value(ReviewSourceProviderManifest {
                        id: FAKE_PROVIDER.to_owned(),
                        label: "Fake forge".to_owned(),
                        capabilities: ReviewSourceCapabilities {
                            pulls_list: true,
                            stack_resolve: true,
                            pull_fetch: true,
                            batched: ReviewSourceBatchCapabilities {
                                pulls_fetch: self.batch_fetch,
                                pulls_get: true,
                                pulls_history: false,
                            },
                        },
                        conversation: self.conversation_capabilities(),
                    })
                    .expect("manifest"),
                )
            }
        } else if operation == contract::OP_PULLS_WATCH.as_str() {
            self.watch(operation, payload)
        } else if operation == contract::OP_PULLS_LIST.as_str() {
            self.pulls(operation, payload)
        } else if operation == contract::OP_PULLS_GET.as_str() {
            Ok(self.get(operation, payload))
        } else if operation == contract::OP_STACK_RESOLVE.as_str() {
            self.stack(operation, payload)
        } else if operation == contract::OP_PULLS_FETCH.as_str() {
            let request: bcode_code_review_models::ReviewSourcePullsFetchRequest =
                serde_json::from_slice(payload).expect("pulls fetch request");
            let mut fetched = Vec::with_capacity(request.pulls.len());
            let summaries = self.summaries();
            for target in request.pulls {
                record(format!("{operation} #{}", target.number));
                let pull = summaries
                    .iter()
                    .find(|pull| pull.number == target.number)
                    .ok_or_else(|| ProviderCallError {
                        code: REVIEW_SOURCE_ERROR_PULL_NOT_FOUND.to_owned(),
                        message: format!("no pull request #{}", target.number),
                    })?;
                let base = target.base_branch;
                fetched.push(ReviewPullFetchResult {
                    number: pull.number,
                    head_ref: format!("refs/heads/{}", pull.head_branch),
                    head_oid: self.rev_parse(&pull.head_branch),
                    base_ref: format!("refs/heads/{base}"),
                    base_oid: self.rev_parse(&base),
                    base_branch: base,
                });
            }
            encode(
                serde_json::to_value(bcode_code_review_models::ReviewSourcePullsFetchResponse {
                    fetched,
                })
                .expect("pulls fetch"),
            )
        } else if operation == contract::OP_PULL_FETCH.as_str() {
            {
                let request: ReviewSourcePullFetchRequest =
                    serde_json::from_slice(payload).expect("fetch request");
                record(format!("{operation} #{}", request.number));
                let pull = self
                    .summaries()
                    .into_iter()
                    .find(|pull| pull.number == request.number)
                    .ok_or_else(|| ProviderCallError {
                        code: REVIEW_SOURCE_ERROR_PULL_NOT_FOUND.to_owned(),
                        message: format!("no pull request #{}", request.number),
                    })?;
                let base = request.base_branch.unwrap_or(pull.base_branch);
                encode(
                    serde_json::to_value(ReviewPullFetchResult {
                        number: pull.number,
                        head_ref: format!("refs/heads/{}", pull.head_branch),
                        head_oid: self.rev_parse(&pull.head_branch),
                        base_ref: format!("refs/heads/{base}"),
                        base_oid: self.rev_parse(&base),
                        base_branch: base,
                    })
                    .expect("fetch"),
                )
            }
        } else {
            Err(ProviderCallError {
                code: "unknown_operation".to_owned(),
                message: operation.to_owned(),
            })
        }
    }
}

/// Answer `operation`'s checked `review-source/v1` request frame with `answer`, which takes the
/// request as JSON and returns the response as JSON: what the test providers are written in.
///
/// # Errors
///
/// `unknown_operation` for an operation the contract does not define, else `answer`'s failure.
///
/// # Panics
///
/// Panics when `answer`'s response is not the operation's response.
pub fn answer_frame(
    operation: &str,
    frame: &[u8],
    answer: impl FnOnce(&[u8]) -> Result<Vec<u8>, ProviderCallError>,
) -> Result<Vec<u8>, ProviderCallError> {
    /// Answer `E` with the JSON-level answer to its request.
    fn bridge<E: bcode_code_review_provider::TypedServiceEndpoint>(
        frame: &[u8],
        request: impl FnOnce(E::Request) -> serde_json::Value,
        answer: impl FnOnce(&[u8]) -> Result<Vec<u8>, ProviderCallError>,
    ) -> Result<Vec<u8>, ProviderCallError>
    where
        E::Request: serde::de::DeserializeOwned,
        E::Response: serde::Serialize + serde::de::DeserializeOwned,
    {
        serve::<E>(frame, |call| {
            let json = serde_json::to_vec(&request(call)).expect("request");
            Ok(serde_json::from_slice(&answer(&json)?).expect("response"))
        })
    }
    macro_rules! bridged {
        ($($endpoint:ident),* $(,)?) => {
            $(
                if operation == source::$endpoint::OPERATION.as_str() {
                    return bridge::<source::$endpoint>(
                        frame,
                        |call| serde_json::to_value(call.request).expect("request"),
                        answer,
                    );
                }
            )*
        };
    }
    if operation == source::ManifestEndpoint::OPERATION.as_str() {
        return bridge::<source::ManifestEndpoint>(frame, |()| serde_json::Value::Null, answer);
    }
    bridged!(
        PullsListEndpoint,
        PullsGetEndpoint,
        PullsHistoryEndpoint,
        StackResolveEndpoint,
        PullFetchEndpoint,
        PullsFetchEndpoint,
        PullsWatchEndpoint,
        PullsActivityEndpoint,
        ThreadReplyEndpoint,
        ThreadResolveEndpoint,
        CommentPostEndpoint,
        ReviewPreviewEndpoint,
        ReviewSubmitEndpoint,
    );
    Err(ProviderCallError {
        code: "unknown_operation".to_owned(),
        message: operation.to_owned(),
    })
}

/// A provider served by `invoke` (checked `review-source/v1` frames), with the manifest it
/// reports.
///
/// # Panics
///
/// Panics when the manifest call fails.
#[must_use]
pub fn remote_source(invoke: crate::provider::ServiceCall) -> crate::provider::RemoteReviewSource {
    type Manifest = source::ManifestEndpoint;
    let frame = bcode_code_review_provider::request_frame::<Manifest>(&()).expect("manifest");
    let manifest = invoke(Manifest::OPERATION.as_str(), frame)
        .and_then(|payload| bcode_code_review_provider::response_of::<Manifest>(&payload))
        .expect("manifest");
    crate::provider::RemoteReviewSource::new(manifest, invoke)
}
