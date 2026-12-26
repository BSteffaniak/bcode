use super::{MAX_IDLE_BACKOFF, MIN_IDLE_BACKOFF, ManagedHarnessError, next_delay, terminal};
use std::time::Duration;

#[test]
fn progress_or_a_held_page_continues_immediately() {
    assert_eq!(next_delay(3, false, MAX_IDLE_BACKOFF), Duration::ZERO);
    assert_eq!(next_delay(0, true, MAX_IDLE_BACKOFF), Duration::ZERO);
}

#[test]
fn unheld_empty_pages_back_off_within_bounds() {
    let mut delay = Duration::ZERO;
    delay = next_delay(0, false, delay);
    assert_eq!(delay, MIN_IDLE_BACKOFF);
    for _ in 0..16 {
        delay = next_delay(0, false, delay);
    }
    assert_eq!(delay, MAX_IDLE_BACKOFF);
    // Progress resets the backoff for the next idle period.
    assert_eq!(
        next_delay(0, false, next_delay(1, false, delay)),
        MIN_IDLE_BACKOFF
    );
}

#[test]
fn ownership_and_shape_failures_end_the_watch_but_transient_failures_retry() {
    for error in [
        ManagedHarnessError::StaleOwner,
        ManagedHarnessError::Invalid,
        ManagedHarnessError::Unsupported,
    ] {
        assert!(terminal(error));
    }
    for error in [
        ManagedHarnessError::Storage,
        ManagedHarnessError::Deadline,
        ManagedHarnessError::Unavailable,
        ManagedHarnessError::Uncertain,
        ManagedHarnessError::Conflict,
    ] {
        assert!(!terminal(error));
    }
}

mod drive {
    use super::super::{ObservationWatches, WATCH_WAIT_MILLIS};
    use crate::harness::ManagedHarnessError;
    use crate::harness_dispatch::{
        ManagedAuthAdmission, ManagedCaller, ManagedSessionBackend, ManagedSessionTask,
    };
    use bcode_harness_models::HarnessServiceResponse;
    use bcode_plugin_sdk::managed_session::{ManagedSessionCall, ManagedSessionPollRequest};
    use bcode_session_models::{ClientId, SessionId};
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// Scripted page results; an exhausted script parks the page like a held native wait.
    #[derive(Default)]
    struct ScriptedBackend {
        script: Mutex<VecDeque<Result<usize, ManagedHarnessError>>>,
        waits: Mutex<Vec<u32>>,
        /// Whether the session has live native work.
        busy: std::sync::atomic::AtomicBool,
        /// Pages observed by the daemon on its own, without a client.
        owned_pages: std::sync::atomic::AtomicUsize,
        /// Queued input sent for a client.
        inputs: std::sync::atomic::AtomicUsize,
        /// Deliveries of what the host decided.
        decisions: std::sync::atomic::AtomicUsize,
        /// Idle native transports released, by session and generation.
        released: Mutex<Vec<(SessionId, u64)>>,
    }

    impl ManagedSessionBackend for ScriptedBackend {
        fn shutdown(&self) -> ManagedSessionTask<'_, ()> {
            Box::pin(async { Ok(()) })
        }
        fn execute<'a>(
            &'a self,
            _caller: &'a ManagedCaller,
            _call: ManagedSessionCall,
        ) -> ManagedSessionTask<'a, HarnessServiceResponse> {
            Box::pin(async { Err(ManagedHarnessError::Unsupported) })
        }
        fn auth_scope<'a>(
            &'a self,
            _caller: &'a ManagedCaller,
            _session_id: SessionId,
            _instance_id: &'a str,
        ) -> ManagedSessionTask<'a, ManagedAuthAdmission> {
            Box::pin(async { Err(ManagedHarnessError::Unsupported) })
        }
        fn poll_observations<'a>(
            &'a self,
            _caller: &'a ManagedCaller,
            _query: &'a ManagedSessionPollRequest,
            wait_millis: u32,
        ) -> ManagedSessionTask<'a, usize> {
            self.waits.lock().unwrap().push(wait_millis);
            let next = self.script.lock().unwrap().pop_front();
            Box::pin(async move {
                match next {
                    Some(result) => result,
                    None => std::future::pending().await,
                }
            })
        }
        fn poll_owned_observations<'a>(
            &'a self,
            _query: &'a ManagedSessionPollRequest,
            _wait_millis: u32,
        ) -> ManagedSessionTask<'a, usize> {
            self.owned_pages
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async {
                tokio::time::sleep(Duration::from_millis(2)).await;
                Ok(0)
            })
        }
        fn native_session_busy(&self, _session_id: SessionId) -> bool {
            self.busy.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn release_idle_transport(
            &self,
            session_id: SessionId,
            generation: u64,
        ) -> ManagedSessionTask<'_, bool> {
            assert!(
                !self.busy.load(std::sync::atomic::Ordering::SeqCst),
                "live native work is never released"
            );
            self.released.lock().unwrap().push((session_id, generation));
            Box::pin(async { Ok(true) })
        }
        fn apply_agent_policy(&self, _session_id: SessionId) -> ManagedSessionTask<'_, bool> {
            self.decisions
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Ok(false) })
        }
        fn release_queued_input<'a>(
            &'a self,
            _caller: &'a ManagedCaller,
            _session_id: SessionId,
        ) -> ManagedSessionTask<'a, bool> {
            self.inputs
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Ok(false) })
        }
    }

    fn fixture(
        script: Vec<Result<usize, ManagedHarnessError>>,
    ) -> (
        Arc<crate::ServerState>,
        Arc<ScriptedBackend>,
        ManagedSessionPollRequest,
    ) {
        let state = Arc::new(crate::tests::test_server_state(
            crate::SessionManager::default(),
        ));
        let backend = Arc::new(ScriptedBackend {
            script: Mutex::new(script.into()),
            ..ScriptedBackend::default()
        });
        let installed: Arc<dyn ManagedSessionBackend> = backend.clone();
        assert!(state.managed_sessions.set(installed).is_ok());
        let query = ManagedSessionPollRequest {
            session_id: SessionId::new().into(),
            instance_id: "instance".into(),
            generation: 1,
            limit: 16,
        };
        (state, backend, query)
    }

    /// Connect `client` with a runtime context, optionally attached to `session`.
    async fn connect(state: &crate::ServerState, client: ClientId, session: Option<SessionId>) {
        state
            .client_runtime_contexts
            .lock()
            .await
            .insert(client, bcode_ipc::ClientRuntimeContext::default());
        if let Some(session) = session {
            state
                .attached_client_sessions
                .lock()
                .await
                .insert(client, session);
        }
    }

    async fn disconnect(state: &crate::ServerState, client: ClientId) {
        state.client_runtime_contexts.lock().await.remove(&client);
        state.attached_client_sessions.lock().await.remove(&client);
    }

    async fn until(condition: impl Fn() -> bool + Send + Sync) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("condition within bound");
    }

    fn live(watches: &ObservationWatches) -> usize {
        watches.live.lock().unwrap().len()
    }

    #[tokio::test]
    async fn pages_are_held_and_a_changed_owner_ends_the_watch() {
        let (state, backend, query) = fixture(vec![
            Ok(2),
            Ok(1),
            Err(ManagedHarnessError::Storage),
            Ok(0),
            Err(ManagedHarnessError::StaleOwner),
        ]);
        let watches = ObservationWatches::default();
        let client = ClientId::new();
        connect(&state, client, None).await;
        watches.start(Arc::downgrade(&state), client, query);
        until(|| backend.waits.lock().unwrap().len() == 5 && live(&watches) == 0).await;
        // Transient failures retry; every page asks the adapter to hold for native output.
        assert!(
            backend
                .waits
                .lock()
                .unwrap()
                .iter()
                .all(|wait| *wait == WATCH_WAIT_MILLIS)
        );
    }

    /// What the session's activity reports as wrong.
    async fn issues(state: &crate::ServerState, session: SessionId) -> Vec<String> {
        let mut issues = Vec::new();
        crate::session_operations::activities_by_id(state, &[(session, None)], false, &mut issues)
            .await;
        issues.retain(|issue| issue.contains("is not being recorded"));
        issues
    }

    #[tokio::test]
    async fn a_conflicting_page_does_not_end_the_observation() {
        let (state, backend, query) =
            fixture(vec![Ok(1), Err(ManagedHarnessError::Conflict), Ok(1)]);
        let session = SessionId::from(query.session_id);
        let watches = ObservationWatches::default();
        let client = ClientId::new();
        connect(&state, client, None).await;
        watches.start(Arc::downgrade(&state), client, query);
        until(|| backend.waits.lock().unwrap().len() == 4).await;
        assert_eq!(live(&watches), 1);
        assert_eq!(issues(&state, session).await, Vec::<String>::new());
        watches.shutdown();
    }

    #[tokio::test]
    async fn a_session_that_cannot_be_observed_says_so_until_it_can() {
        let mut script = vec![Err(ManagedHarnessError::Conflict); 4];
        script.push(Ok(1));
        let (state, backend, query) = fixture(script);
        let session = SessionId::from(query.session_id);
        let watches = ObservationWatches::default();
        let client = ClientId::new();
        connect(&state, client, None).await;
        watches.start(Arc::downgrade(&state), client, query.clone());
        until(|| backend.waits.lock().unwrap().len() == 4).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(issues(&state, session).await.len(), 1);
        until(|| backend.waits.lock().unwrap().len() == 6).await;
        assert_eq!(issues(&state, session).await, Vec::<String>::new());
        watches.shutdown();

        // A failure that no retry can mend ends the watch, and the session goes on saying so.
        backend
            .script
            .lock()
            .unwrap()
            .push_back(Err(ManagedHarnessError::Invalid));
        watches.start(Arc::downgrade(&state), client, query);
        until(|| live(&watches) == 0).await;
        assert_eq!(issues(&state, session).await.len(), 1);
    }

    #[tokio::test]
    async fn repeated_start_is_idempotent_and_shutdown_stops_watches() {
        let (state, backend, query) = fixture(Vec::new());
        let watches = ObservationWatches::default();
        let client = ClientId::new();
        connect(&state, client, None).await;
        watches.start(Arc::downgrade(&state), client, query.clone());
        // Another attached client asking for the same generation shares the session's watch.
        watches.start(Arc::downgrade(&state), ClientId::new(), query.clone());
        until(|| backend.waits.lock().unwrap().len() == 1).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(backend.waits.lock().unwrap().len(), 1);
        assert_eq!(live(&watches), 1);
        // A new generation replaces the attachment's watch.
        watches.start(
            Arc::downgrade(&state),
            client,
            ManagedSessionPollRequest {
                generation: 2,
                ..query
            },
        );
        until(|| backend.waits.lock().unwrap().len() == 2).await;
        assert_eq!(live(&watches), 1);
        watches.shutdown();
        assert_eq!(live(&watches), 0);
    }

    #[tokio::test]
    async fn a_short_lived_requester_hands_ingestion_to_the_attached_client() {
        // Held pages return (here: empty) so each next page re-checks the attached clients.
        let mut script = vec![Ok(1); 3];
        script.extend(std::iter::repeat_n(Ok(0), 1000));
        let (state, backend, query) = fixture(script);
        let watches = ObservationWatches::default();
        let requester = ClientId::new();
        let attached = ClientId::new();
        let query_session = SessionId::from(query.session_id);
        connect(&state, attached, Some(query.session_id.into())).await;
        // The request's connection closes as soon as it is answered.
        watches.start(Arc::downgrade(&state), requester, query);
        until(|| backend.waits.lock().unwrap().len() >= 4).await;
        assert_eq!(live(&watches), 1);
        // An attached client keeps the native process: it is never released under it.
        assert!(backend.released.lock().unwrap().is_empty());
        // Once no interactive client remains attached, ingestion stops and the idle native
        // process is released, exactly once, for the watched generation.
        disconnect(&state, attached).await;
        until(|| live(&watches) == 0).await;
        assert_eq!(*backend.released.lock().unwrap(), vec![(query_session, 1)]);
    }

    #[tokio::test]
    async fn native_work_running_when_the_last_client_leaves_is_observed_until_it_ends() {
        let mut script = vec![Ok(1)];
        script.extend(std::iter::repeat_n(Ok(0), 1000));
        let (state, backend, query) = fixture(script);
        backend
            .busy
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let watches = ObservationWatches::default();
        let attached = ClientId::new();
        connect(&state, attached, Some(query.session_id.into())).await;
        watches.start(Arc::downgrade(&state), attached, query);
        until(|| backend.inputs.load(std::sync::atomic::Ordering::SeqCst) >= 1).await;
        // The client leaves mid-work: the daemon keeps observing on its own.
        disconnect(&state, attached).await;
        until(|| {
            backend
                .owned_pages
                .load(std::sync::atomic::Ordering::SeqCst)
                >= 3
        })
        .await;
        assert_eq!(live(&watches), 1);
        // What the host decided still reaches the agent, but no input is sent for nobody.
        let inputs = backend.inputs.load(std::sync::atomic::Ordering::SeqCst);
        let decisions = backend.decisions.load(std::sync::atomic::Ordering::SeqCst);
        until(|| backend.decisions.load(std::sync::atomic::Ordering::SeqCst) > decisions + 1).await;
        assert_eq!(
            backend.inputs.load(std::sync::atomic::Ordering::SeqCst),
            inputs
        );
        // Running work is never released, even with nobody attached.
        assert!(backend.released.lock().unwrap().is_empty());
        // The work ends: nothing is left to observe, the watch stops and the now idle native
        // process is released.
        backend
            .busy
            .store(false, std::sync::atomic::Ordering::SeqCst);
        until(|| live(&watches) == 0).await;
        assert_eq!(backend.released.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn native_work_is_observed_by_the_daemon_while_the_only_client_is_refused() {
        let (state, backend, query) = fixture(vec![Err(ManagedHarnessError::StaleOwner)]);
        backend
            .busy
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let watches = ObservationWatches::default();
        let attached = ClientId::new();
        connect(&state, attached, Some(query.session_id.into())).await;
        watches.start(Arc::downgrade(&state), attached, query);
        until(|| backend.decisions.load(std::sync::atomic::Ordering::SeqCst) >= 3).await;
        // The refused client is not asked for every page, and nothing is sent in its name.
        assert_eq!(backend.waits.lock().unwrap().len(), 1);
        assert_eq!(backend.inputs.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(live(&watches), 1);
        backend
            .busy
            .store(false, std::sync::atomic::Ordering::SeqCst);
        until(|| live(&watches) == 0).await;
        assert!(backend.released.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_delegated_child_is_observed_for_its_parent_until_its_work_settles() {
        let (state, backend, query) = fixture(Vec::new());
        backend
            .busy
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let watches = ObservationWatches::default();
        watches.start_delegated(Arc::downgrade(&state), query.clone());
        // Nobody is attached: the daemon observes and delivers what the host decided.
        until(|| backend.decisions.load(std::sync::atomic::Ordering::SeqCst) >= 3).await;
        assert!(
            backend
                .owned_pages
                .load(std::sync::atomic::Ordering::SeqCst)
                >= 3
        );
        assert_eq!(backend.inputs.load(std::sync::atomic::Ordering::SeqCst), 0);
        // Repeating the start keeps the one watch.
        watches.start_delegated(Arc::downgrade(&state), query.clone());
        assert_eq!(live(&watches), 1);
        // The child settles: the watch stops and keeps the idle transport for a continuation.
        backend
            .busy
            .store(false, std::sync::atomic::Ordering::SeqCst);
        until(|| live(&watches) == 0).await;
        assert!(backend.released.lock().unwrap().is_empty());

        // An attached client takes over a delegated watch.
        backend
            .busy
            .store(true, std::sync::atomic::Ordering::SeqCst);
        watches.start_delegated(Arc::downgrade(&state), query.clone());
        until(|| live(&watches) == 1).await;
        let client = ClientId::new();
        connect(&state, client, Some(query.session_id.into())).await;
        backend.script.lock().unwrap().push_back(Ok(1));
        watches.start(Arc::downgrade(&state), client, query);
        until(|| backend.inputs.load(std::sync::atomic::Ordering::SeqCst) >= 1).await;
        watches.shutdown();
        drop(state);
    }
}
