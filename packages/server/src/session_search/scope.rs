//! What the search indexes cover of the sessions that a request asks for.
//!
//! A provider knows only the sessions it was given. The host therefore compares each provider's
//! durable checkpoints with the session catalog and with the end of each session, and reports what
//! a search could not see. It never takes a session for current because nobody said otherwise:
//! other daemons write to the same sessions, and this one can have been stopped before it ingested
//! a commit. This reads no event log. The last sequence of a session is looked up once and then
//! known until its files change, and one search looks up only a bounded number of them.

use super::{
    ServerState, canonical_generation_fingerprint, canonical_session_tail,
    projected_generation_fingerprint,
};
use bcode_session::SessionStoreStamp;
use bcode_session_models::{SessionId, SessionSummary};
use bcode_session_search::{
    SearchExecutionKind, SearchOmission, SearchOmissionReason, SessionSearchFilters,
    SessionSearchProviderInfo,
};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::{Instant, timeout_at};

/// Sessions whose last sequence one search looks up. Further ones count as not verified.
pub(super) const MAX_TAIL_CHECKS: usize = 32;
/// How long a session that could not be read is left alone, so that it does not take the place of
/// sessions that can be.
const UNREADABLE_PAUSE: Duration = Duration::from_mins(1);

/// The last sequence of each session that this process has looked up.
#[derive(Debug, Default)]
pub(super) struct SessionTails(Mutex<BTreeMap<SessionId, SessionTail>>);

#[derive(Debug, Clone)]
enum SessionTail {
    /// The session ends here for as long as its files have this stamp.
    Known(SessionStoreStamp, Option<u64>),
    UnreadableUntil(Instant),
}

impl SessionTails {
    /// Remember a tail that was read after `stamp`. Without a stamp it cannot be trusted later.
    pub(super) async fn remember(
        &self,
        session_id: SessionId,
        stamp: Option<SessionStoreStamp>,
        tail: Option<u64>,
    ) {
        let mut tails = self.0.lock().await;
        match stamp {
            Some(stamp) => tails.insert(session_id, SessionTail::Known(stamp, tail)),
            None => tails.remove(&session_id),
        };
    }

    async fn mark_unreadable(&self, session_id: SessionId) {
        self.0.lock().await.insert(
            session_id,
            SessionTail::UnreadableUntil(Instant::now() + UNREADABLE_PAUSE),
        );
    }

    /// Forget sessions that are gone, and return what is known of the others.
    async fn retain(&self, known: &BTreeSet<SessionId>) -> BTreeMap<SessionId, SessionTail> {
        let mut tails = self.0.lock().await;
        tails.retain(|session_id, _| known.contains(session_id));
        tails.clone()
    }
}

/// Read the stamp of one session. In-memory sessions have none.
pub(super) async fn read_stamp(
    state: &ServerState,
    session_id: SessionId,
) -> Option<SessionStoreStamp> {
    read_stamps(state, vec![session_id])
        .await
        .remove(&session_id)
}

async fn read_stamps(
    state: &ServerState,
    session_ids: Vec<SessionId>,
) -> BTreeMap<SessionId, SessionStoreStamp> {
    let Some(root) = state.sessions.session_store_root() else {
        return BTreeMap::new();
    };
    tokio::task::spawn_blocking(move || {
        session_ids
            .into_iter()
            .filter_map(|session_id| {
                Some((session_id, SessionStoreStamp::read(&root, session_id)?))
            })
            .collect()
    })
    .await
    .unwrap_or_default()
}

/// The sessions that a request asks for, as the canonical catalog knows them.
pub(super) struct SearchScope {
    sessions: BTreeMap<SessionId, ScopedSession>,
    /// Requested sessions that the catalog does not hold.
    unknown_sessions: u64,
    catalog_available: bool,
}

struct ScopedSession {
    /// Identity of records that an earlier projection derived.
    earlier_fingerprint: String,
    fingerprint: String,
    /// The last sequence of the session, when this search could make sure of it.
    tail: Option<VerifiedTail>,
}

/// The last sequence of a session as its store has it now. Without a sequence it has no events.
#[derive(Clone, Copy)]
struct VerifiedTail(Option<u64>);

/// What one provider's index holds of a [`SearchScope`].
#[derive(Default)]
pub(super) struct ScopeCoverage {
    pub(super) indexed_sessions: Option<u64>,
    pub(super) omissions: Vec<SearchOmission>,
}

impl SearchScope {
    /// Read the scope of `filters` within `patience`. What is left then counts as not verified.
    pub(super) async fn load(
        state: &ServerState,
        filters: &SessionSearchFilters,
        patience: Duration,
    ) -> Self {
        let deadline = Instant::now() + patience;
        let catalog_available = matches!(
            timeout_at(deadline, state.sessions.wait_catalog_loaded()).await,
            Ok(Ok(()))
        );
        let summaries = state.sessions.all_session_summaries().await;
        let known = summaries
            .iter()
            .map(|summary| summary.id)
            .collect::<BTreeSet<_>>();
        let unknown_sessions = filters.session_ids.difference(&known).count() as u64;
        let mut in_scope = summaries
            .iter()
            .filter(|summary| summary_in_scope(summary, filters))
            .collect::<Vec<_>>();
        // The latest sessions are the most likely to have gone on.
        in_scope.sort_by_key(|summary| std::cmp::Reverse(summary.updated_at_ms));
        let tails = verified_tails(state, &in_scope, &known, deadline).await;
        let sessions = in_scope
            .into_iter()
            .map(|summary| {
                let earlier_fingerprint = canonical_generation_fingerprint(summary);
                (
                    summary.id,
                    ScopedSession {
                        fingerprint: projected_generation_fingerprint(&earlier_fingerprint),
                        earlier_fingerprint,
                        tail: tails.get(&summary.id).copied().map(VerifiedTail),
                    },
                )
            })
            .collect();
        Self {
            sessions,
            unknown_sessions,
            catalog_available,
        }
    }

    /// Compare the scope with the checkpoints of `provider`, as discovery reported them.
    pub(super) fn coverage(&self, provider: &SessionSearchProviderInfo) -> ScopeCoverage {
        let indexed = provider
            .status
            .coverage
            .iter()
            .map(|coverage| (coverage.generation.session_id, coverage))
            .collect::<BTreeMap<_, _>>();
        let mut counts = BTreeMap::<SearchOmissionReason, u64>::new();
        let mut omit = |reason, count: u64| {
            if count > 0 {
                *counts.entry(reason).or_default() += count;
            }
        };
        omit(SearchOmissionReason::NotIndexed, self.unknown_sessions);
        omit(
            SearchOmissionReason::UnknownSessions,
            u64::from(!self.catalog_available),
        );
        let mut indexed_sessions = 0;
        for (session_id, session) in &self.sessions {
            let Some(coverage) = indexed.get(session_id) else {
                omit(SearchOmissionReason::NotIndexed, 1);
                continue;
            };
            indexed_sessions += 1;
            let through = coverage.indexed_through_sequence;
            let outdated = coverage.generation.fingerprint == session.earlier_fingerprint;
            let foreign = !outdated && coverage.generation.fingerprint != session.fingerprint;
            // Ingestion refuses a session that is not the one it indexed, or that got shorter.
            if foreign || session.tail.is_some_and(|tail| through > tail.0) {
                omit(SearchOmissionReason::RebuildRequired, 1);
                continue;
            }
            omit(SearchOmissionReason::OutdatedIndex, u64::from(outdated));
            let behind = coverage.generation.last_sequence > through
                || session.tail.is_some_and(|tail| tail.0 > through);
            if behind {
                omit(SearchOmissionReason::BehindHistory, 1);
            } else if session.tail.is_none() {
                omit(SearchOmissionReason::NotVerified, 1);
            }
            // A scan counts the shortened texts it comes across, which is more precise.
            if matches!(
                provider.capabilities.execution,
                SearchExecutionKind::Indexed
            ) {
                omit(
                    SearchOmissionReason::TruncatedText,
                    coverage.truncated_records,
                );
            }
        }
        ScopeCoverage {
            indexed_sessions: Some(indexed_sessions),
            omissions: counts
                .into_iter()
                .map(|(reason, count)| SearchOmission { reason, count })
                .collect(),
        }
    }
}

/// The last sequences of `in_scope` that are known or can be looked up until `deadline`.
async fn verified_tails(
    state: &ServerState,
    in_scope: &[&SessionSummary],
    known: &BTreeSet<SessionId>,
    deadline: Instant,
) -> BTreeMap<SessionId, Option<u64>> {
    let tails = &state.session_search_dirty.tails;
    let remembered = tails.retain(known).await;
    let ids = in_scope.iter().map(|summary| summary.id).collect();
    let stamps = timeout_at(deadline, read_stamps(state, ids))
        .await
        .unwrap_or_default();
    let mut verified = BTreeMap::new();
    let mut to_read = Vec::new();
    for summary in in_scope {
        match remembered.get(&summary.id) {
            Some(SessionTail::Known(stamp, tail)) if stamps.get(&summary.id) == Some(stamp) => {
                verified.insert(summary.id, *tail);
            }
            Some(SessionTail::UnreadableUntil(until)) if Instant::now() < *until => {}
            _ => to_read.push(summary.id),
        }
    }
    for session_id in to_read.into_iter().take(MAX_TAIL_CHECKS) {
        // One session that is busy must not hold up the hits that the providers have ready.
        match timeout_at(deadline, canonical_session_tail(state, session_id)).await {
            Ok(Ok(tail)) => {
                verified.insert(session_id, tail);
            }
            Ok(Err(_)) => tails.mark_unreadable(session_id).await,
            Err(_) => break,
        }
    }
    verified
}

/// Whether a session can hold records that the request's session filters accept.
fn summary_in_scope(summary: &SessionSummary, filters: &SessionSearchFilters) -> bool {
    (filters.session_ids.is_empty() || filters.session_ids.contains(&summary.id))
        && filters
            .working_directory
            .as_ref()
            .is_none_or(|directory| directory == &summary.working_directory)
        && filters
            .after_timestamp_ms
            .is_none_or(|after| summary.updated_at_ms >= after)
        && filters
            .before_timestamp_ms
            .is_none_or(|before| summary.created_at_ms <= before)
        && (filters.sources.is_empty()
            || summary
                .import
                .as_ref()
                .is_some_and(|import| filters.sources.contains(&import.source_id)))
}
