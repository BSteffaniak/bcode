//! A client that attaches gets the newest prompts, and reads the older ones in pages.

use super::*;

#[tokio::test]
async fn a_client_attaches_with_recent_prompts_and_pages_through_older_ones() {
    let root = tempfile::tempdir().unwrap();
    let sessions = SessionManager::persistent(root.path()).unwrap();
    let state = Arc::new(crate::tests::test_server_state(sessions));
    let socket = crate::tests::test_socket_dir().unwrap();
    let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket.path().join("prompts.sock"));
    let listener = LocalIpcListener::bind(&endpoint).unwrap();
    let serving = Arc::clone(&state);
    let server = tokio::spawn(async move {
        while let Ok(stream) = listener.accept().await {
            let state = Arc::clone(&serving);
            tokio::spawn(async move {
                let _ = handle_client(stream, state).await;
            });
        }
    });
    let session = state
        .sessions
        .create_session(None, root.path().to_path_buf())
        .await
        .unwrap()
        .id;
    let count = 2 * bcode_session_models::SESSION_INPUT_HISTORY_PAGE_ENTRIES + 5;
    let prompts: Vec<_> = (0..count).map(|index| format!("prompt {index}")).collect();
    for text in &prompts {
        state
            .sessions
            .append_user_message(session, ClientId::new(), text.clone())
            .await
            .unwrap();
    }

    let client = bcode_client::BcodeClient::new(endpoint).with_runtime_context(None);
    let mut connection = client.connect("prompts").await.unwrap();
    let attached = connection
        .attach_session_recent_with_input_history(session, 4)
        .await
        .unwrap();
    let mut entries = attached.input_history;
    assert_eq!(
        entries.len(),
        bcode_session_models::SESSION_INPUT_HISTORY_PAGE_ENTRIES
    );
    let mut older_before = attached.input_history_older_before;
    let mut pages = 0;
    while let Some(before) = older_before {
        let page = client
            .session_input_history_before(session, before)
            .await
            .unwrap();
        older_before = page.older_before;
        entries.splice(..0, page.entries);
        pages += 1;
    }
    assert_eq!(pages, 2);
    drop(connection);
    server.abort();
    state.request_shutdown();
    state.sessions.shutdown_catalog_updates().await;
    drop(state);

    let texts: Vec<_> = entries.into_iter().map(|entry| entry.text).collect();
    assert_eq!(texts, prompts);
}
