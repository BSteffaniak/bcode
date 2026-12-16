//! Rescheduling sessions whose owner died with work in flight.
//!
//! A daemon that dies mid-turn leaves its sessions' runtime work recorded as active, their
//! turns unfinished and their queued turns waiting, with no scheduler anywhere. The daemon that
//! comes next recovers those sessions on its own instead of waiting for a client to attach:
//!
//! * at startup, for every session still holding the lease record of an owner that ended
//!   without releasing it;
//! * whenever it takes a session over from such an owner later, as when another daemon of
//!   the same state location dies while this one runs.
//!
//! Recovery is the attach path's: abandoned work is re-admitted or finished as failed, and a
//! session with pending input gets a scheduler. A session with a delegation work queue is
//! rechecked: undelivered dispatch notifications are sent and queued tasks are dispatched. It needs the session's ownership, so a session
//! another live daemon owns is left to that daemon.

use std::sync::{Arc, Weak};

use bcode_session_models::SessionId;
use tokio::sync::broadcast::error::RecvError;

use super::ServerState;

/// Sessions recovered at startup, at most.
const STARTUP_LIMIT: usize = 4_096;

/// Start recovering orphaned sessions: those found at startup now, and those taken over
/// later as they are.
pub async fn start(state: &Arc<ServerState>) {
    let Some(mut takeovers) = state.sessions.subscribe_ownership_takeovers() else {
        return;
    };
    let orphaned = match state
        .sessions
        .sessions_with_dead_owners(STARTUP_LIMIT)
        .await
    {
        Ok(orphaned) => orphaned,
        Err(error) => {
            tracing::warn!(%error, "cannot list sessions left by a stopped daemon");
            Vec::new()
        }
    };
    if !orphaned.is_empty() {
        tracing::info!(
            sessions = orphaned.len(),
            "recovering sessions a stopped daemon left behind"
        );
    }
    let weak = Arc::downgrade(state);
    let mut shutdown = state.subscribe_shutdown();
    tokio::spawn(async move {
        for session_id in orphaned {
            if !recover(&weak, session_id).await {
                return;
            }
        }
        loop {
            let session_id = tokio::select! {
                _ = shutdown.recv() => return,
                received = takeovers.recv() => match received {
                    Ok(session_id) => session_id,
                    Err(RecvError::Lagged(missed)) => {
                        tracing::warn!(missed, "missed session takeovers to recover");
                        continue;
                    }
                    Err(RecvError::Closed) => return,
                },
            };
            if !recover(&weak, session_id).await {
                return;
            }
        }
    });
}

/// Recover one session; `false` once the server is gone.
async fn recover(state: &Weak<ServerState>, session_id: SessionId) -> bool {
    let Some(state) = state.upgrade() else {
        return false;
    };
    if state
        .shutdown_requested
        .load(std::sync::atomic::Ordering::SeqCst)
    {
        return false;
    }
    tracing::debug!(%session_id, "recovering a session taken over from a stopped owner");
    super::recover_abandoned_session_runtime_work_best_effort(&state, session_id).await;
    super::delegation_queue::recheck(&state, session_id).await;
    true
}
