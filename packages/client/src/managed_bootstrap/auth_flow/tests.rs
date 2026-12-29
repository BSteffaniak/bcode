use super::*;
use bcode_provider_auth_models::managed::{
    AuthCustodyMode, AuthNamespace, AuthReadiness, ManagedFlowPhase,
};

fn protocol_flow(
    connection: ClientConnection,
    session_id: bcode_session_models::SessionId,
) -> ManagedSessionAuthFlow {
    ManagedSessionAuthFlow {
        connection,
        session_id,
        instance_id: "primary".into(),
        namespace: AuthNamespace {
            plugin_id: "example.native".into(),
            credential_namespace: "/native/config".into(),
        },
        custody: AuthCustodyMode::NativeManaged,
        handle: None,
        revision: None,
        uncertain: false,
        begin_attempted: false,
        terminal_attempted: false,
    }
}

#[cfg(unix)]
#[tokio::test]
async fn dedicated_auth_flow_preserves_caller_and_redacts_sensitive_surface() {
    let directory = crate::ipc_test_support::private_directory();
    let socket_directory = directory.path().join("ipc");
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
        .create(&socket_directory)
        .unwrap();
    let socket_directory = socket_directory.canonicalize().unwrap();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(
            &std::fs::metadata(&socket_directory).unwrap().permissions()
        ) & 0o777,
        0o700
    );
    let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket_directory.join("auth.sock"));
    let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).unwrap();
    let session_id = bcode_session_models::SessionId::new();
    let handle = ManagedAuthHandle {
        daemon_epoch: "boot".into(),
        flow_id: 1,
    };
    let snapshot = ManagedFlowSnapshot {
        handle: handle.clone(),
        revision: 1,
        phase: ManagedFlowPhase::Pending,
        readiness: AuthReadiness::LoginRequired,
        needs_sensitive_interaction: true,
    };
    let server = tokio::spawn(async move {
        let mut stream = listener.accept().await.unwrap();
        let envelope = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
        let bcode_ipc::Request::ManagedSession { request } =
            bcode_ipc::decode_request(&envelope.payload).unwrap()
        else {
            panic!("expected auth only");
        };
        let begin = request
            .decode::<endpoint::AuthBeginEndpoint>()
            .unwrap()
            .request;
        assert_eq!(begin.session_id, session_id.into());
        assert_eq!(begin.instance_id, "primary");
        let response =
            bcode_ipc::ManagedSessionResponse::new::<endpoint::AuthBeginEndpoint>(&snapshot);
        reply(&mut stream, envelope.request_id, response.unwrap()).await;
        let envelope = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
        let bcode_ipc::Request::ManagedSession { request } =
            bcode_ipc::decode_request(&envelope.payload).unwrap()
        else {
            panic!("expected auth only");
        };
        let read = request
            .decode::<endpoint::AuthInteractionEndpoint>()
            .unwrap()
            .request;
        assert_eq!(read.session_id, session_id.into());
        assert_eq!(read.instance_id, "primary");
        assert_eq!(read.handle, snapshot.handle);
        let interaction = Some(bcode_plugin_sdk::managed_session::ManagedAuthInteraction {
            revision: 1,
            interaction: SensitiveAuthInteraction::Input {
                request_id: "sensitive-request".into(),
            },
        });
        let response = bcode_ipc::ManagedSessionResponse::new::<endpoint::AuthInteractionEndpoint>(
            &interaction,
        );
        reply(&mut stream, envelope.request_id, response.unwrap()).await;
    });
    let stream = bcode_ipc::LocalIpcStream::connect(&endpoint).await.unwrap();
    let connection = connection(stream);
    let mut flow = protocol_flow(connection, session_id);
    assert!(flow.status().await.is_err());
    assert_eq!(flow.begin().await.unwrap().handle, handle);
    assert!(flow.begin().await.is_err());
    let mut rendered = false;
    flow.with_sensitive_interaction(|value| {
        assert_eq!(value.unwrap().request_id(), "sensitive-request");
        rendered = true;
    })
    .await
    .unwrap();
    assert!(rendered);
    server.await.unwrap();
    // A lost exchange permanently fences this channel instead of allowing mutation replay.
    assert!(flow.status().await.is_err());
    assert!(flow.uncertain);
    assert!(flow.cancel().await.is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn readiness_preserves_only_typed_host_failure_code_without_sensitive_message_or_replay() {
    let directory = crate::ipc_test_support::private_directory();
    let socket = directory.path().join("ipc");
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
        .create(&socket)
        .unwrap();
    let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket.join("auth-error.sock"));
    let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).unwrap();
    let server = tokio::spawn(async move {
        let mut stream = listener.accept().await.unwrap();
        let envelope = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
        let bcode_ipc::Request::ManagedSession { request } =
            bcode_ipc::decode_request(&envelope.payload).unwrap()
        else {
            panic!("expected auth request");
        };
        assert_eq!(request.operation, "auth-status");
        let response = bcode_ipc::response_envelope(
            envelope.request_id,
            &bcode_ipc::Response::Err(bcode_ipc::ErrorResponse::new(
                "managed_session_unsupported",
                "private-native-detail-do-not-forward",
            )),
        )
        .unwrap();
        bcode_ipc::send_envelope(&mut stream, &response)
            .await
            .unwrap();
        // The client must not retry after receiving a rejected preflight.
        assert!(bcode_ipc::recv_envelope(&mut stream).await.is_err());
    });
    let stream = bcode_ipc::LocalIpcStream::connect(&endpoint).await.unwrap();
    let connection = connection(stream);
    let mut flow = protocol_flow(connection, bcode_session_models::SessionId::new());
    let error = flow.readiness().await.unwrap_err();
    assert!(
        matches!(&error, ClientError::Server { code, .. } if code == "managed_session_unsupported")
    );
    assert!(!error.to_string().contains("private-native-detail"));
    assert!(flow.uncertain);
    assert!(flow.readiness().await.is_err());
    drop(flow);
    server.await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn readiness_tells_that_the_daemon_is_gone() {
    let directory = crate::ipc_test_support::private_directory();
    let socket = directory.path().join("ipc");
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
        .create(&socket)
        .unwrap();
    let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket.join("auth-gone.sock"));
    let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).unwrap();
    let stream = bcode_ipc::LocalIpcStream::connect(&endpoint).await.unwrap();
    drop(listener.accept().await.unwrap());
    let session_id = bcode_session_models::SessionId::new();
    let mut flow = protocol_flow(connection(stream), session_id);
    let error = flow.readiness().await.unwrap_err();
    assert!(error.is_daemon_unavailable(), "{error:?}");
    // The exchange may have arrived, so that this channel takes no other.
    assert!(flow.uncertain);
}

/// Answer request `id` with one managed-session response frame.
async fn reply(
    stream: &mut bcode_ipc::LocalIpcStream,
    id: u64,
    response: bcode_ipc::ManagedSessionResponse,
) {
    let response = bcode_ipc::response_envelope(
        id,
        &bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::ManagedSession { response }),
    )
    .unwrap();
    bcode_ipc::send_envelope(stream, &response).await.unwrap();
}

/// A verified-looking connection over `stream`, with no reconnection.
fn connection(stream: bcode_ipc::LocalIpcStream) -> ClientConnection {
    ClientConnection {
        stream,
        incoming: bcode_ipc::EnvelopeReceiver::default(),
        next_request_id: 1,
        client_id: Some(bcode_session_models::ClientId::new()),
        pending_events: std::collections::VecDeque::default(),
        request_timeout: std::time::Duration::from_secs(1),
        reconnect_client: None,
        generation: 0,
        reconnect_name: std::sync::Arc::from(""),
        verified_daemon: None,
        restore_state: crate::ConnectionRestoreState::default(),
        presence: crate::presence::Presence::default(),
    }
}
