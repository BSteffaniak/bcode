//! Tells a managed tool queue when its grant may have become invalid.
//!
//! `Grant::check` decides whether a grant still holds; it reads canonical session state and is
//! too expensive to repeat while nothing happens. This watch names the moments to repeat it:
//!
//! * the daemon was asked to stop;
//! * a client's runtime context (bootstrap, workspace) or a session namespace changed, for a
//!   grant issued to a client;
//! * the session's agent selection changed;
//! * the session recorded an agent, workspace or native ownership change, or, for a grant under
//!   a parent's delegating authority, the parent did.
//!
//! A change only prompts the check, it never decides anything, so reporting too many is safe.
//! What has no notification (the agent catalog behind an unselected agent, a workspace path that
//! resolves elsewhere) is found by the queue's periodic check, and before any call runs under
//! the grant.
use crate::{ServerState, harness_dispatch::ManagedCaller};
use bcode_harness_models::HarnessObservationKind;
use bcode_session_models::{
    SessionEvent, SessionEventKind, SessionId, external_harness::ExternalHarnessOperationRecord,
};
use std::sync::Weak;
use tokio::sync::broadcast;

/// Subscribe before the check whose result the watch keeps current.
pub(super) struct GrantWatch {
    state: Weak<ServerState>,
    shutdown: broadcast::Receiver<()>,
    /// See `ServerState::tool_authority_changes`.
    authority: broadcast::Receiver<Option<SessionId>>,
    session: SessionEvents,
    parent: Option<SessionEvents>,
}

struct SessionEvents {
    id: SessionId,
    /// `None` once the session's event source ended, until renewed.
    events: Option<broadcast::Receiver<SessionEvent>>,
}

impl SessionEvents {
    async fn subscribe(state: &ServerState, id: SessionId) -> Self {
        let mut session = Self { id, events: None };
        session.renew(state).await;
        session
    }

    async fn renew(&mut self, state: &ServerState) {
        if self.events.is_none() {
            self.events = state
                .sessions
                .subscribe_session_events(self.id)
                .await
                .ok()
                .map(|subscription| subscription.events);
        }
    }

    /// Wait for an event the grant depends on, missed events, or the end of the source.
    async fn changed(&mut self) {
        while let Some(events) = &mut self.events {
            match events.recv().await {
                Ok(event) if !affects_grant(&event) => {}
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => return,
                Err(broadcast::error::RecvError::Closed) => {
                    self.events = None;
                    return;
                }
            }
        }
        std::future::pending::<()>().await;
    }
}

impl GrantWatch {
    /// Watch what `caller`'s grant for `session` depends on: a client's own authority, or the
    /// parent session's when that delegated.
    pub(super) async fn subscribe(
        state: &std::sync::Arc<ServerState>,
        session: SessionId,
        caller: &ManagedCaller,
    ) -> Self {
        let shutdown = state.shutdown.subscribe();
        let authority = state.tool_authority_changes.subscribe();
        let parent = match caller {
            ManagedCaller::ParentDelegation { parent } => {
                Some(SessionEvents::subscribe(state, *parent).await)
            }
            // Decisions never hold a grant.
            ManagedCaller::Client(_)
            | ManagedCaller::Invocation { .. }
            | ManagedCaller::Decision { .. }
            | ManagedCaller::HostDecision { .. } => None,
        };
        Self {
            state: std::sync::Arc::downgrade(state),
            shutdown,
            authority,
            session: SessionEvents::subscribe(state, session).await,
            parent,
        }
    }

    /// Wait until the grant should be checked again. Cancelling the wait loses no change.
    pub(super) async fn changed(&mut self) {
        let (session, delegated) = (self.session.id, self.parent.is_some());
        let authority = async {
            // Missed changes, or an ended daemon state, are changes too.
            while let Ok(changed) = self.authority.recv().await {
                if changed.map_or(!delegated, |changed| changed == session) {
                    return;
                }
            }
        };
        let parent = async {
            match &mut self.parent {
                Some(parent) => parent.changed().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = self.shutdown.recv() => {}
            () = authority => {}
            () = self.session.changed() => {}
            () = parent => {}
        }
    }

    /// Follow a session whose event source ended (it was unloaded and loaded again). Call it
    /// before checking the grant.
    pub(super) async fn renew(&mut self) {
        if let Some(state) = self.state.upgrade() {
            self.session.renew(&state).await;
            if let Some(parent) = &mut self.parent {
                parent.renew(&state).await;
            }
        }
    }
}

/// Whether `event` changes anything `Grant::check` reads from the session.
fn affects_grant(event: &SessionEvent) -> bool {
    match &event.kind {
        SessionEventKind::AgentChanged { .. }
        | SessionEventKind::WorkingDirectoryChanged { .. } => true,
        SessionEventKind::ExternalHarnessOperation { operation } => match &operation.record {
            // Native output, committed continuously while the agent works, changes the routing
            // target only when it confirms the native identity.
            ExternalHarnessOperationRecord::ObservationPage { page, .. } => {
                page.observations.iter().any(|observation| {
                    matches!(
                        observation.kind,
                        HarnessObservationKind::BindingConfirmed { .. }
                    )
                })
            }
            _ => true,
        },
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::Arc, time::Duration};

    /// Close the source `events` follows, as when its session is unloaded.
    fn close(session: &mut SessionEvents) {
        session.events = Some(broadcast::channel(1).1);
    }

    async fn announced(watch: &mut GrantWatch) {
        tokio::time::timeout(Duration::from_secs(20), watch.changed())
            .await
            .expect("a change must be announced");
    }

    #[tokio::test]
    async fn a_closed_event_source_is_a_change_and_is_followed_again_once_renewed() {
        let root = tempfile::tempdir().unwrap();
        let sessions = bcode_session::SessionManager::default();
        let mut ids = Vec::new();
        for _ in 0..2 {
            let session = sessions.create_session(None, root.path().into()).await;
            ids.push(session.unwrap().id);
        }
        let state = Arc::new(crate::tests::test_server_state(sessions));
        let caller = ManagedCaller::ParentDelegation { parent: ids[1] };
        let mut watch = GrantWatch::subscribe(&state, ids[0], &caller).await;

        close(&mut watch.session);
        announced(&mut watch).await;
        close(watch.parent.as_mut().unwrap());
        announced(&mut watch).await;

        watch.renew().await;
        for id in ids {
            state
                .sessions
                .append_agent_changed(id, "plan".into())
                .await
                .unwrap();
            announced(&mut watch).await;
        }
        drop(watch);
        drop(state);
    }
}
