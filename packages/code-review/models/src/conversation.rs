//! A pull request's conversation as a forge holds it: its state and review decision, reviews,
//! requested reviewers, inline threads, conversation comments, checks, and what the viewer may
//! do. Provider-neutral: providers map their own vocabulary onto these types, and say which
//! operations they serve in [`ConversationCapabilities`]. See
//! `docs/review-forge-conversation.md`.

use crate::ReviewConversationSnapshot;
use crate::{
    CheckState, Checks, PullActivity, PullReview, ReviewState, ReviewVerdict, VerdictSupport,
};

/// Error code: the viewer may not do this (for example approve their own pull request).
pub const REVIEW_SOURCE_ERROR_NOT_PERMITTED: &str = "not_permitted";
/// Error code: the pull request moved since it was read (for example a new head).
pub const REVIEW_SOURCE_ERROR_STALE: &str = "stale";
/// Error code: comments cannot be placed on lines of the pull request, and the request does not
/// allow them in the review's body.
pub const REVIEW_SOURCE_ERROR_UNPLACED: &str = "unplaced";
/// Error code: the forge could not be reached or is rate limiting.
pub const REVIEW_SOURCE_ERROR_UNAVAILABLE: &str = "unavailable";
/// Error code: a change was sent to the forge, but whether it was made is not known (for example
/// because the answer was lost). Sending it again could make it twice.
pub const REVIEW_SOURCE_ERROR_OUTCOME_UNKNOWN: &str = "outcome_unknown";

impl VerdictSupport {
    /// Whether `verdict` is accepted.
    #[must_use]
    pub const fn supports(&self, verdict: ReviewVerdict) -> bool {
        match verdict {
            ReviewVerdict::Comment => self.comment,
            ReviewVerdict::Approve => self.approve,
            ReviewVerdict::RequestChanges => self.request_changes,
        }
    }

    /// Whether any verdict is accepted (the provider submits reviews).
    #[must_use]
    pub const fn any(&self) -> bool {
        self.comment || self.approve || self.request_changes
    }

    /// The accepted verdicts, in display order.
    #[must_use]
    pub fn verdicts(&self) -> Vec<ReviewVerdict> {
        [
            ReviewVerdict::Comment,
            ReviewVerdict::Approve,
            ReviewVerdict::RequestChanges,
        ]
        .into_iter()
        .filter(|verdict| self.supports(*verdict))
        .collect()
    }
}

impl Checks {
    /// How many checks are in `state`.
    #[must_use]
    pub fn count(&self, state: CheckState) -> usize {
        self.checks
            .iter()
            .filter(|check| check.state == state)
            .count()
    }
}

impl PullActivity {
    /// The newest time of a review, or of a comment (its last edit, else when it was written), in
    /// milliseconds since the Unix epoch; 0 when none has a time.
    #[must_use]
    pub fn latest_ms(&self) -> u64 {
        let reviews = self.reviews.iter().filter_map(|review| review.at_ms);
        let comments = self
            .threads
            .iter()
            .flat_map(|thread| &thread.comments)
            .chain(&self.comments)
            .filter_map(|comment| comment.updated_at_ms.or(comment.created_at_ms));
        reviews.chain(comments).max().unwrap_or(0)
    }

    /// Each reviewer's latest review that states a verdict (approved, changes requested, or
    /// dismissed), else their latest, newest first. Pending reviews are left out.
    #[must_use]
    pub fn latest_reviews(&self) -> Vec<&PullReview> {
        let mut latest: Vec<&PullReview> = Vec::new();
        for review in &self.reviews {
            if review.state == ReviewState::Pending {
                continue;
            }
            let judging = matches!(
                review.state,
                ReviewState::Approved | ReviewState::ChangesRequested | ReviewState::Dismissed
            );
            match latest
                .iter_mut()
                .find(|kept| kept.author.login == review.author.login)
            {
                Some(kept) => {
                    let kept_judges = matches!(
                        kept.state,
                        ReviewState::Approved
                            | ReviewState::ChangesRequested
                            | ReviewState::Dismissed
                    );
                    if judging || !kept_judges {
                        *kept = review;
                    }
                }
                None => latest.push(review),
            }
        }
        latest.sort_by_key(|review| std::cmp::Reverse(review.at_ms));
        latest
    }

    /// Unresolved inline threads.
    #[must_use]
    pub fn open_threads(&self) -> usize {
        self.threads
            .iter()
            .filter(|thread| !thread.resolved)
            .count()
    }
}

/// Pull request threads a snapshot keeps at most.
pub const MAX_SNAPSHOT_THREADS: usize = 1_000;
/// Comments of one thread a snapshot keeps at most (the first, and the latest ones).
pub const MAX_SNAPSHOT_COMMENTS: usize = 100;
/// Bytes of one comment body a snapshot keeps at most, not counting the `…` that marks a cut.
pub const MAX_SNAPSHOT_BODY_BYTES: usize = 16 * 1024;

/// The id agents use for a pull request thread: `<repository>#<number>:<provider thread id>`.
#[must_use]
pub fn pull_thread_ref(repository: &str, number: u64, thread_id: &str) -> String {
    format!("{repository}#{number}:{thread_id}")
}

/// Whether `id` names a pull request thread ([`pull_thread_ref`]) rather than a local one.
#[must_use]
pub fn is_pull_thread_ref(id: &str) -> bool {
    id.split_once('#')
        .and_then(|(_, rest)| rest.split_once(':'))
        .is_some_and(|(number, thread)| {
            !number.is_empty()
                && number.bytes().all(|byte| byte.is_ascii_digit())
                && !thread.is_empty()
        })
}

impl ReviewConversationSnapshot {
    /// The snapshot within the bounds: at most [`MAX_SNAPSHOT_THREADS`] threads (the rest
    /// counted in `omitted`), [`MAX_SNAPSHOT_COMMENTS`] comments per thread (the first and the
    /// latest, the cut marked in the first kept reply), and [`MAX_SNAPSHOT_BODY_BYTES`] per body
    /// (a cut marked with `…`).
    #[must_use]
    pub fn bounded(mut self) -> Self {
        if self.threads.len() > MAX_SNAPSHOT_THREADS {
            self.omitted +=
                u64::try_from(self.threads.len() - MAX_SNAPSHOT_THREADS).unwrap_or(u64::MAX);
            self.threads.truncate(MAX_SNAPSHOT_THREADS);
        }
        for record in &mut self.threads {
            let comments = &mut record.thread.comments;
            if comments.len() > MAX_SNAPSHOT_COMMENTS {
                let dropped = comments.len() - MAX_SNAPSHOT_COMMENTS;
                comments.drain(1..=dropped);
                if let Some(next) = comments.get_mut(1) {
                    next.body = format!("[{dropped} earlier replies left out]\n\n{}", next.body);
                }
            }
            for comment in comments.iter_mut() {
                if comment.body.len() > MAX_SNAPSHOT_BODY_BYTES {
                    let mut end = MAX_SNAPSHOT_BODY_BYTES;
                    while !comment.body.is_char_boundary(end) {
                        end -= 1;
                    }
                    comment.body.truncate(end);
                    comment.body.push('…');
                }
            }
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ConversationCapabilities, Participant, PullState, RemoteComment, RemoteThread,
        ViewerAbilities,
    };
    use crate::{ParticipantKind, PullThreadRecord, RemoteAnchor, ThreadPlacement};

    fn review(login: &str, state: ReviewState, at: u64) -> PullReview {
        PullReview {
            id: format!("{login}{at}"),
            author: Participant {
                login: login.to_owned(),
                ..Participant::default()
            },
            state,
            body: String::new(),
            at_ms: Some(at),
            commit_oid: None,
            url: None,
        }
    }

    #[test]
    fn a_later_comment_does_not_hide_a_reviewers_verdict() {
        let activity = PullActivity {
            number: 1,
            title: String::new(),
            head_oid: String::new(),
            state: PullState::Open,
            author: None,
            description: String::new(),
            url: None,
            decision: None,
            reviews: vec![
                review("ana", ReviewState::Approved, 1),
                review("ana", ReviewState::Commented, 2),
                review("raj", ReviewState::Commented, 3),
                review("raj", ReviewState::ChangesRequested, 4),
                review("li", ReviewState::Pending, 5),
            ],
            requested: Vec::new(),
            threads: Vec::new(),
            comments: Vec::new(),
            checks: Checks::default(),
            viewer: ViewerAbilities::default(),
            updated_at_ms: None,
        };
        let latest: Vec<(&str, ReviewState)> = activity
            .latest_reviews()
            .into_iter()
            .map(|review| (review.author.login.as_str(), review.state))
            .collect();
        assert_eq!(
            latest,
            vec![
                ("raj", ReviewState::ChangesRequested),
                ("ana", ReviewState::Approved)
            ]
        );
        assert_eq!(activity.latest_ms(), 5);
    }

    #[test]
    fn capabilities_default_to_nothing_and_read_old_manifests() {
        let capabilities: ConversationCapabilities = serde_json::from_str("{}").expect("parse");
        assert_eq!(capabilities, ConversationCapabilities::default());
        assert!(!capabilities.verdicts.any());
        let verdicts = VerdictSupport {
            comment: true,
            approve: true,
            request_changes: false,
        };
        assert_eq!(
            verdicts.verdicts(),
            vec![ReviewVerdict::Comment, ReviewVerdict::Approve]
        );
    }

    #[test]
    fn pull_thread_refs_are_told_from_local_ids() {
        let id = pull_thread_ref("o/r", 12, "PRRT_kw");
        assert_eq!(id, "o/r#12:PRRT_kw");
        assert!(is_pull_thread_ref(&id));
        assert!(!is_pull_thread_ref("thread-0123abcd"));
        assert!(!is_pull_thread_ref("o/r#x:T"));
        assert!(!is_pull_thread_ref("o/r#12:"));
    }

    #[test]
    fn snapshots_are_bounded_with_marked_cuts() {
        let comment = |index: usize, body: String| RemoteComment {
            id: format!("C{index}"),
            author: Participant {
                login: "kevin".to_owned(),
                name: None,
                kind: ParticipantKind::User,
                url: None,
                is_viewer: false,
            },
            body,
            created_at_ms: None,
            updated_at_ms: None,
            url: None,
            review_id: None,
        };
        let record = |index: usize| PullThreadRecord {
            id: pull_thread_ref("o/r", 1, &format!("T{index}")),
            provider: "github".to_owned(),
            provider_label: "GitHub".to_owned(),
            repository: "o/r".to_owned(),
            number: 1,
            location: "the review".to_owned(),
            placement: ThreadPlacement::OnLayer,
            thread: RemoteThread {
                id: format!("T{index}"),
                anchor: RemoteAnchor::default(),
                resolved: false,
                outdated: true,
                can_reply: false,
                can_resolve: false,
                comments: (0..MAX_SNAPSHOT_COMMENTS + 5)
                    .map(|index| comment(index, format!("body {index}")))
                    .collect(),
            },
        };
        let mut snapshot = ReviewConversationSnapshot {
            threads: (0..MAX_SNAPSHOT_THREADS + 3).map(record).collect(),
            omitted: 0,
            read_at_ms: 1,
        };
        snapshot.threads[0].thread.comments[0].body = "é".repeat(MAX_SNAPSHOT_BODY_BYTES);
        let bounded = snapshot.bounded();
        assert_eq!(bounded.threads.len(), MAX_SNAPSHOT_THREADS);
        assert_eq!(bounded.omitted, 3);
        let comments = &bounded.threads[0].thread.comments;
        assert_eq!(comments.len(), MAX_SNAPSHOT_COMMENTS);
        assert!(comments[0].body.len() <= MAX_SNAPSHOT_BODY_BYTES + '…'.len_utf8());
        assert!(comments[0].body.ends_with('…'));
        assert!(comments[1].body.starts_with("[5 earlier replies left out]"));
        assert!(comments[1].body.ends_with("body 6"));
        assert_eq!(
            comments.last().map(|comment| comment.body.as_str()),
            Some("body 104")
        );
    }
}
