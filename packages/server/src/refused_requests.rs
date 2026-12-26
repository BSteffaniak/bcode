//! Sessions whose model refused their last request because its use is limited.
//!
//! Only this daemon's own turns are known here. A harness records its limits in the session.

use bcode_model::{ProviderError, ProviderErrorCategory};
use bcode_session_models::{
    MAX_SESSION_GLANCE_PREVIEW_BYTES, SessionGlanceOutcome, SessionId, bounded_preview_text,
};
use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

/// How many sessions are remembered. The one whose limit was met first is forgotten first.
const MOST_SESSIONS: usize = 1024;

#[derive(Debug)]
struct Limit {
    met_at_ms: u64,
    reason: Option<String>,
    until_ms: Option<u64>,
    /// A retry waits for the end of it.
    retries: bool,
}

/// The sessions that wait for a usage limit to end, or ended a turn for it.
#[derive(Debug, Default)]
pub struct RefusedRequests(Mutex<BTreeMap<SessionId, Limit>>);

impl RefusedRequests {
    /// Remember that `error` ended a request, when a limit was the reason.
    pub(crate) fn met(&self, session_id: SessionId, error: &ProviderError, now_ms: u64) {
        if error.category != ProviderErrorCategory::RateLimit {
            return;
        }
        let retry = error.retry.as_ref();
        let until_ms = retry
            .and_then(|retry| retry.retry_at_unix)
            .map(|at| at.saturating_mul(1000))
            .or_else(|| {
                retry
                    .and_then(|retry| retry.retry_after_ms)
                    .map(|after| now_ms.saturating_add(after))
            });
        let (reason, _) = bounded_preview_text(&error.message, MAX_SESSION_GLANCE_PREVIEW_BYTES);
        let mut limits = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if limits.len() >= MOST_SESSIONS
            && !limits.contains_key(&session_id)
            && let Some(oldest) = limits
                .iter()
                .min_by_key(|(_, limit)| limit.met_at_ms)
                .map(|(id, _)| *id)
        {
            limits.remove(&oldest);
        }
        limits.insert(
            session_id,
            Limit {
                met_at_ms: now_ms,
                reason: (!reason.is_empty()).then_some(reason),
                until_ms,
                retries: false,
            },
        );
    }

    /// A retry waits for `delay`, which may be shorter or longer than the provider said.
    pub(crate) fn retries_in(&self, session_id: SessionId, delay: Duration, now_ms: u64) {
        let mut limits = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(limit) = limits.get_mut(&session_id) {
            let delay = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
            limit.until_ms = limit
                .until_ms
                .or_else(|| Some(now_ms.saturating_add(delay)));
            limit.retries = true;
        }
    }

    /// The session asks its model again.
    pub(crate) fn forget(&self, session_id: SessionId) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&session_id);
    }

    /// The limit that the session's last request met, as the outcome of its turn. A turn that is not
    /// `active` any more although a retry was to come was ended meanwhile, not by the limit.
    pub(crate) fn outcome(
        &self,
        session_id: SessionId,
        active: bool,
    ) -> Option<SessionGlanceOutcome> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&session_id)
            .filter(|limit| active || !limit.retries)
            .map(|limit| SessionGlanceOutcome::UsageLimit {
                reason: limit.reason.clone(),
                until_ms: limit.until_ms,
                goes_on: limit.retries,
            })
    }
}

#[cfg(test)]
#[path = "refused_requests_tests.rs"]
mod tests;
