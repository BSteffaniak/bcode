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
//! rechecked: undelivered dispatch notifications are sent and queued tasks are dispatched. The
//! parent of a delegated child is told what the ended daemon was to tell
//! ([`super::child_outcome_notifications::take_over`]). It needs the session's ownership, so a session
//! another live daemon owns is left to that daemon.

use std::collections::BTreeSet;
use std::sync::{Arc, Weak};

use bcode_session_models::SessionId;
use tokio::sync::broadcast::Receiver;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};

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
        let mut waiting = BTreeSet::from_iter(orphaned);
        let mut starts = true;
        loop {
            while let Some(session_id) = waiting.pop_first() {
                if !recover(&weak, session_id).await {
                    return;
                }
                receive_waiting(&mut takeovers, session_id, &mut waiting);
            }
            // After the turns that go on are known.
            if std::mem::take(&mut starts)
                && let Some(state) = weak.upgrade()
            {
                Box::pin(super::child_outcome_notifications::recover(&state)).await;
            }
            tokio::select! {
                _ = shutdown.recv() => return,
                received = takeovers.recv() => match received {
                    Ok(session_id) => {
                        waiting.insert(session_id);
                    }
                    Err(RecvError::Lagged(missed)) => warn_missed(missed),
                    Err(RecvError::Closed) => return,
                },
            }
        }
    });
}

/// Receive the takeovers announced while `recovered` was, before they are too many for the
/// channel. Recovery takes the session over itself, which needs no second one.
fn receive_waiting(
    takeovers: &mut Receiver<SessionId>,
    recovered: SessionId,
    waiting: &mut BTreeSet<SessionId>,
) {
    loop {
        match takeovers.try_recv() {
            Ok(taken_over) if taken_over == recovered => {}
            Ok(taken_over) => {
                waiting.insert(taken_over);
            }
            Err(TryRecvError::Lagged(missed)) => warn_missed(missed),
            Err(TryRecvError::Empty | TryRecvError::Closed) => return,
        }
    }
}

fn warn_missed(missed: u64) {
    tracing::warn!(missed, "missed session takeovers to recover");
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
    Box::pin(super::child_outcome_notifications::take_over(
        &state, session_id,
    ))
    .await;
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{test_server_state, test_working_directory};
    use bcode_session::{SessionManager, SessionOwnershipKind};
    use bcode_session_models::{RuntimeWorkKind, RuntimeWorkStatus, SessionEventKind, WorkId};
    use std::path::Path;
    use std::time::Duration;

    const CHILD_ROOT: &str = "BCODE_KILLED_DAEMON_TEST_ROOT";

    /// The session manager of the daemon called `name`.
    fn manager(root: &Path, name: &str) -> SessionManager {
        SessionManager::persistent_lazy_with_metrics_and_lease_owner(
            root.join("sessions"),
            bcode_metrics::MetricsRegistry::disabled(),
            bcode_session::lease::SessionLeaseOwnerContext {
                build_fingerprint: Some(name.to_owned()),
                daemon_instance_id: Some(name.to_owned()),
                ..Default::default()
            },
        )
    }

    #[test]
    fn a_recovery_is_not_repeated_for_its_own_takeover_and_loses_no_other() {
        let (announce, mut takeovers) = tokio::sync::broadcast::channel(2);
        let mut waiting = BTreeSet::new();
        let mut others = BTreeSet::new();
        // Many more than the channel holds, with another daemon's session after each.
        for _ in 0..100 {
            let (recovered, other) = (SessionId::new(), SessionId::new());
            announce.send(recovered).expect("announced");
            announce.send(other).expect("announced");
            others.insert(other);
            receive_waiting(&mut takeovers, recovered, &mut waiting);
        }
        assert_eq!(waiting, others);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn ordinary_recovery_leaves_a_dead_execution_owner_for_workflow_recovery() {
        use bcode_session_models::{
            EXECUTION_SESSION_PROVENANCE_VERSION, ExecutionSessionContextMode,
            ExecutionSessionProvenance,
        };
        let root = tempfile::tempdir().unwrap();
        let sessions = manager(root.path(), "workflow");
        let parent = sessions
            .create_session(None, test_working_directory())
            .await
            .unwrap();
        let child = sessions
            .create_fresh_execution_session(
                None,
                ExecutionSessionProvenance {
                    version: EXECUTION_SESSION_PROVENANCE_VERSION,
                    owner: "workflow".into(),
                    run_id: "run".into(),
                    node_id: "node".into(),
                    activation_id: None,
                    attempt: 1,
                    parent_session_id: parent.id,
                    workspace_snapshot: Some("snapshot".into()),
                    context_mode: ExecutionSessionContextMode::FreshIsolated,
                    parent_generation: None,
                },
                None,
            )
            .await
            .unwrap()
            .id;
        sessions.release_session_ownership(child).await.unwrap();
        drop(sessions);
        let store = root.path().join("sessions");
        crate::session_migration_execution::tests::leave_dead_owner(&store, child);
        assert!(bcode_session::lease::session_has_dead_owner(&store, child));
        let state = Arc::new(test_server_state(manager(root.path(), "observer")));
        let mut takeovers = state.sessions.subscribe_ownership_takeovers().unwrap();
        let result = crate::recover_abandoned_session_runtime_work(&state, child).await;
        assert!(matches!(
            result,
            Err(crate::ServerError::OperationUnauthorized(_))
        ));
        assert!(matches!(
            takeovers.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        assert!(!state.sessions.session_is_owned(child).await);
        assert!(bcode_session::lease::session_has_dead_owner(&store, child));
        state.request_shutdown();
    }

    /// The daemon that is killed: it runs a turn until then.
    #[tokio::test]
    async fn killed_daemon_child() {
        let Some(root) = std::env::var_os(CHILD_ROOT).map(std::path::PathBuf::from) else {
            return;
        };
        let sessions = manager(&root, "killed");
        let state = Arc::new(test_server_state(sessions.clone()));
        crate::session_feed_publisher::start(&state, root.join("sessions"));
        let session = sessions
            .create_session(None, test_working_directory())
            .await
            .expect("session")
            .id;
        let _held = sessions
            .acquire_session_ownership(session, SessionOwnershipKind::RuntimeWork)
            .await
            .expect("held");
        sessions
            .append_runtime_work_started(
                session,
                SessionEventKind::RuntimeWorkStarted {
                    work_id: WorkId::new("model_turn"),
                    kind: RuntimeWorkKind::ModelTurn,
                    label: "model turn turn".to_owned(),
                    tool_call_id: None,
                    plugin_id: None,
                    service_interface: None,
                    operation: None,
                    parent_work_id: None,
                    started_at_ms: Some(1),
                    cancellable: true,
                },
            )
            .await
            .expect("work");
        sessions
            .append_model_turn_started(session, "turn".to_owned())
            .await
            .expect("turn");
        while !busy(&root, session) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        std::fs::write(root.join("ready.tmp"), session.to_string()).expect("ready");
        std::fs::rename(root.join("ready.tmp"), root.join("ready")).expect("ready");
        std::future::pending::<()>().await;
    }

    fn busy(root: &Path, session: SessionId) -> bool {
        bcode_session_feed::read_marker(&root.join("sessions"), session)
            .expect("readable")
            .is_some_and(|marker| marker.busy)
    }

    #[tokio::test]
    async fn work_of_a_daemon_killed_while_this_one_runs_is_recovered_once() {
        let root = tempfile::tempdir().expect("root");
        // This daemon runs before the other one does, so startup finds nothing to recover.
        let sessions = manager(root.path(), "running");
        let state = Arc::new(test_server_state(sessions.clone()));
        crate::session_feed_publisher::start(&state, root.path().join("sessions"));
        start(&state).await;
        let mut child =
            tokio::process::Command::new(std::env::current_exe().expect("test executable"))
                .args([
                    "--exact",
                    "orphan_recovery::tests::killed_daemon_child",
                    "--nocapture",
                ])
                .env(CHILD_ROOT, root.path())
                .stdout(std::process::Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .expect("child");
        let ready = root.path().join("ready");
        tokio::time::timeout(Duration::from_secs(30), async {
            while !ready.exists() {
                assert!(child.try_wait().expect("child status").is_none());
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("child ready");
        let session: SessionId = std::fs::read_to_string(ready)
            .expect("ready")
            .parse()
            .expect("session id");
        child.kill().await.expect("kill");
        assert!(busy(root.path(), session));

        let mut events = sessions.subscribe_mutations();
        sessions
            .load_current_session(session)
            .await
            .expect("open the session");
        tokio::time::timeout(Duration::from_secs(20), async {
            while busy(root.path(), session) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the turn was recovered");
        // Opening again finds nothing more to do.
        crate::recover_abandoned_session_runtime_work_best_effort(&state, session).await;
        sessions.load_current_session(session).await.expect("again");
        let history = sessions.session_history(session).await.expect("history");
        let ended = |matches: fn(&SessionEventKind) -> bool| {
            history.iter().filter(|event| matches(&event.kind)).count()
        };
        assert_eq!(
            ended(|kind| matches!(
                kind,
                SessionEventKind::RuntimeWorkFinished {
                    status: RuntimeWorkStatus::Failed,
                    ..
                }
            )),
            1
        );
        assert_eq!(
            ended(|kind| matches!(kind, SessionEventKind::ModelTurnFinished { .. })),
            1
        );
        assert!(events.try_recv().is_ok(), "recovered by this daemon");
        state.request_shutdown();
    }
}
