//! Exercise the real client reconnect path with two attached sessions and an offline provider.

use std::{path::Path, sync::Arc, time::Duration};

use bcode_client::{BcodeClient, ClientConnection, ClientError};
use bcode_config::BcodeConfig;
use bcode_ipc::{ClientRuntimeContext, Event, IpcEndpoint, LocalIpcListener};
use bcode_session::SessionManager;
use bcode_session_models::{SessionEventKind, SessionId};
use tokio::{sync::oneshot, task::JoinSet};

use super::{PROVIDER, config, fixture_state};

// Close every transport before reopening the same socket and database. In particular, don't
// let a surviving handler (or its selection cache) satisfy a post-restart request.
fn serve(
    endpoint: &IpcEndpoint,
    sessions: SessionManager,
    config: BcodeConfig,
) -> (oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    let state = Arc::new(fixture_state(sessions, config));
    let listener = LocalIpcListener::bind(endpoint).unwrap();
    let (stop, mut stopped) = oneshot::channel();
    let task = tokio::spawn(async move {
        let mut handlers = JoinSet::new();
        loop {
            tokio::select! {
                _ = &mut stopped => break,
                stream = listener.accept() => {
                    handlers.spawn(crate::handle_client(stream.unwrap(), Arc::clone(&state)));
                }
                Some(result) = handlers.join_next() => { result.unwrap().unwrap(); }
            }
        }
        handlers.shutdown().await;
        state.sessions.shutdown_catalog_updates().await;
    });
    (stop, task)
}

fn client(endpoint: &IpcEndpoint, config: &BcodeConfig) -> BcodeClient {
    BcodeClient::new(endpoint.clone()).with_runtime_context(Some(ClientRuntimeContext {
        config_launch: Some(Box::default()),
        effective_config_toml: Some(Box::new(
            bcode_config::encode_effective_config(config).unwrap(),
        )),
        ..Default::default()
    }))
}

async fn switch(
    client: &BcodeClient,
    session: SessionId,
    revision: u64,
    model: &str,
    account: &str,
) -> Result<u64, ClientError> {
    client
        .set_session_model_checked(
            session,
            revision,
            Some(PROVIDER.into()),
            model.into(),
            Some(account.into()),
            None,
        )
        .await
}

async fn assert_selection(
    client: &BcodeClient,
    connection: &mut ClientConnection,
    session: SessionId,
    revision: u64,
    model: &str,
    account: &str,
) {
    let history = connection.attach_session_recent(session, 16).await.unwrap();
    let last = history
        .iter()
        .rev()
        .find(|event| matches!(event.kind, SessionEventKind::ModelChanged { .. }))
        .unwrap();
    assert_eq!(last.session_id, session);
    assert_eq!(last.sequence, revision);
    assert!(matches!(&last.kind, SessionEventKind::ModelChanged {
        provider, model: selected, account_reference: Some(reference), ..
    } if provider == PROVIDER && selected == model && reference == account));
    assert_eq!(
        client.session_model_revision(session).await.unwrap(),
        revision
    );
    let status = client.session_model_status(session).await.unwrap();
    assert_eq!(status.provider_plugin_id.as_deref(), Some(PROVIDER));
    assert_eq!(status.effective_model_id.as_deref(), Some(model));
    assert_eq!(status.account_reference.as_deref(), Some(account));
}

async fn await_restore(connection: &mut ClientConnection, expected: SessionId) {
    let original = connection.client_id().unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Event::SessionViewResyncRequired { session_id } =
                connection.recv_event().await.unwrap()
            {
                assert_eq!(session_id, expected);
                if connection.client_id().unwrap() != original {
                    return;
                }
            }
        }
    })
    .await
    .expect("attached client did not resync after daemon replacement");
}

async fn create(sessions: &SessionManager, root: &Path) -> SessionId {
    sessions
        .create_session(None, root.to_path_buf())
        .await
        .unwrap()
        .id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_preserves_independent_accounts_and_rejects_stale_switch() {
    let root = tempfile::tempdir().unwrap();
    let config = config(root.path());
    let store = root.path().join("sessions");
    let sessions = SessionManager::persistent(&store).unwrap();
    let first = create(&sessions, root.path()).await;
    let second = create(&sessions, root.path()).await;
    let sockets = crate::tests::test_socket_dir().unwrap();
    let endpoint = IpcEndpoint::unix_socket(sockets.path().join("accounts.sock"));
    let (stop, daemon) = serve(&endpoint, sessions, config.clone());
    let left = client(&endpoint, &config);
    let right = client(&endpoint, &config);
    let mut a = left.connect("first").await.unwrap();
    let mut b = right.connect("second").await.unwrap();
    a.attach_session_recent(first, 16).await.unwrap();
    b.attach_session_recent(second, 16).await.unwrap();
    let (first_revision, second_revision) = tokio::join!(
        switch(&left, first, 0, "glm-5", "go"),
        switch(&right, second, 0, "grok-4.7", "work"),
    );
    let first_revision = first_revision.unwrap();
    let second_revision = second_revision.unwrap();
    tokio::join!(
        assert_selection(&left, &mut a, first, first_revision, "glm-5", "go"),
        assert_selection(&right, &mut b, second, second_revision, "grok-4.7", "work"),
    );
    // The second client reads the first session before its owner switches accounts.
    let stale = right.session_model_revision(first).await.unwrap();
    assert_eq!(stale, first_revision);
    let latest = switch(&left, first, first_revision, "gpt-5", "sol")
        .await
        .unwrap();
    assert!(latest > stale);
    stop.send(()).unwrap();
    daemon.await.unwrap();

    // Keep the attached streams, but issue the mutation on a fresh request lane: an
    // interrupted write must not be retried implicitly just to reach the stale check.
    let left = client(&endpoint, &config);
    let right = client(&endpoint, &config);
    let (stop, daemon) = serve(
        &endpoint,
        SessionManager::persistent(&store).unwrap(),
        config,
    );
    tokio::join!(await_restore(&mut a, first), await_restore(&mut b, second));
    let error = switch(&right, first, stale, "glm-5", "go")
        .await
        .unwrap_err();
    assert!(matches!(error, ClientError::Server { code, .. } if code == "model_revision_conflict"));
    tokio::join!(
        assert_selection(&left, &mut a, first, latest, "gpt-5", "sol"),
        assert_selection(&right, &mut b, second, second_revision, "grok-4.7", "work"),
    );
    stop.send(()).unwrap();
    daemon.await.unwrap();
}
