//! Explicit native terminal login lifecycle on the existing sealed auth caller connection.
use super::{ManagedSessionAuthFlow, invalid};
use crate::ClientError;
use bcode_harness_models::HarnessLoginPlan;
use bcode_plugin_sdk::managed_session::{
    ManagedTerminalPrepareRequest, ManagedTerminalRequest, contract::client as endpoint,
};
use bcode_provider_auth_models::managed::{
    ManagedFlowPhase, ManagedFlowSnapshot, SensitiveAuthInteraction,
};
use std::{io::IsTerminal as _, process::Stdio};

impl ManagedSessionAuthFlow {
    /// Execute supported native login on an explicitly yielded client terminal.
    ///
    /// The caller must obtain explicit user consent and suspend its TUI terminal ownership before
    /// calling, then restore ownership on every return. No credentials or launch plan enter UI
    /// serialization. Returns `(child_exit_success, reinspected_flow)`; neither child exit nor
    /// reaping establishes readiness. Only the returned host observation describes readiness.
    /// # Errors
    /// Rejects non-terminals, duplicate preparation, unsupported custody, mismatched namespace,
    /// executable/version failures, transport loss and uncertain lifecycle. Never retries login.
    pub async fn terminal_handoff(
        &mut self,
        interface_id: String,
    ) -> Result<(bool, ManagedFlowSnapshot), ClientError> {
        if !std::io::stdin().is_terminal()
            || !std::io::stdout().is_terminal()
            || self.handle.is_some()
            || self.begin_attempted
            || self.terminal_attempted
            || self.uncertain
            || self.custody != bcode_provider_auth_models::managed::AuthCustodyMode::NativeManaged
        {
            return Err(invalid());
        }
        // Retain the fence even if this future is dropped between framed exchanges or during
        // executable verification. Generic auth input/cancel must never replace terminal custody.
        self.terminal_attempted = true;
        let result = self.run_terminal(interface_id).await;
        if result.is_err() {
            self.uncertain = true;
        }
        result
    }

    async fn run_terminal(
        &mut self,
        interface_id: String,
    ) -> Result<(bool, ManagedFlowSnapshot), ClientError> {
        let (selection, plan) = self.prepare_terminal(interface_id).await?;
        verify_executable(&plan).await?;
        // Cancellation/spawn/wait failure cannot authorize replay or claim the child was reaped.
        self.uncertain = true;
        let status = tokio::process::Command::new(&plan.executable)
            .args(&plan.arguments)
            .env_clear()
            .envs(&plan.environment)
            .current_dir(&plan.working_directory)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .status()
            .await
            .map_err(|_| invalid())?;
        self.uncertain = false;
        self.finish_terminal(&selection, status.success()).await
    }

    async fn finish_terminal(
        &mut self,
        selection: &ManagedTerminalRequest,
        child_exit_success: bool,
    ) -> Result<(bool, ManagedFlowSnapshot), ClientError> {
        self.exchange::<endpoint::TerminalReapedEndpoint>(&endpoint::TerminalReapedRequest {
            request: selection.clone(),
        })
        .await?;
        let snapshot = self
            .exchange::<endpoint::TerminalContinueEndpoint>(&endpoint::TerminalContinueRequest {
                request: selection.clone(),
            })
            .await?;
        let snapshot = self.accept(snapshot)?;
        if snapshot.phase == ManagedFlowPhase::Settled {
            self.exchange::<endpoint::TerminalAcknowledgeEndpoint>(
                &endpoint::TerminalAcknowledgeRequest {
                    request: selection.clone(),
                },
            )
            .await?;
        }
        Ok((child_exit_success, snapshot))
    }

    async fn prepare_terminal(
        &mut self,
        interface_id: String,
    ) -> Result<(ManagedTerminalRequest, HarnessLoginPlan), ClientError> {
        if interface_id.is_empty()
            || interface_id.len() > 256
            || interface_id.chars().any(char::is_control)
        {
            return Err(invalid());
        }
        self.begin_attempted = true;
        let request = ManagedTerminalPrepareRequest {
            session_id: self.session_id.into(),
            instance_id: self.instance_id.clone(),
            interface_id: interface_id.clone(),
        };
        let snapshot = self
            .exchange::<endpoint::TerminalPrepareEndpoint>(&endpoint::TerminalPrepareRequest {
                request,
            })
            .await?;
        let snapshot = self.accept(snapshot)?;
        if snapshot.phase != ManagedFlowPhase::Pending || !snapshot.needs_sensitive_interaction {
            return Err(invalid());
        }
        let mut selection = ManagedTerminalRequest {
            session_id: self.session_id.into(),
            instance_id: self.instance_id.clone(),
            interface_id,
            handle: snapshot.handle,
            interaction_id: String::new(),
        };
        let interaction = self
            .exchange::<endpoint::TerminalInteractionEndpoint>(
                &endpoint::TerminalInteractionRequest {
                    request: selection.clone(),
                },
            )
            .await?;
        let Some(interaction) = interaction else {
            return Err(invalid());
        };
        let revision = interaction.revision;
        let interaction = &interaction.interaction;
        if !matches!(interaction, SensitiveAuthInteraction::NativeHandoff { .. }) {
            return Err(invalid());
        }
        if !interaction.is_valid() || self.revision.is_some_and(|previous| revision < previous) {
            self.uncertain = true;
            return Err(invalid());
        }
        self.revision = Some(revision);
        selection.interaction_id = interaction.request_id().to_owned();
        let plan = self
            .exchange::<endpoint::TerminalHandoffEndpoint>(&endpoint::TerminalHandoffRequest {
                request: selection.clone(),
            })
            .await?;
        plan.validate().map_err(|_| invalid())?;
        if plan.namespace != self.namespace || plan.method.custody != self.custody {
            self.uncertain = true;
            return Err(invalid());
        }
        Ok((selection, plan))
    }
}

async fn verify_executable(plan: &HarnessLoginPlan) -> Result<(), ClientError> {
    use tokio::io::AsyncReadExt as _;
    let mut child = tokio::process::Command::new(&plan.executable)
        .arg("--version")
        .env_clear()
        .envs(&plan.environment)
        .current_dir(&plan.working_directory)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| invalid())?;
    let mut stdout = child.stdout.take().ok_or_else(invalid)?;
    let verified = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let mut bytes = Vec::new();
        (&mut stdout)
            .take(4097)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| invalid())?;
        if bytes.len() > 4096 {
            return Err(invalid());
        }
        let status = child.wait().await.map_err(|_| invalid())?;
        Ok(status.success()
            && std::str::from_utf8(&bytes).is_ok_and(|text| {
                text.trim() == plan.expected_version
                    || text
                        .split_whitespace()
                        .any(|part| part == plan.expected_version)
            }))
    })
    .await;
    if !matches!(verified, Ok(Ok(true))) {
        let _ = child.kill().await;
        let _ = child.wait().await;
        return Err(invalid());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn native_terminal_reinspects_independently_of_child_exit() {
        use bcode_provider_auth_models::managed::AuthReadiness;
        for child_exit_success in [false, true] {
            for readiness in [AuthReadiness::LoginRequired, AuthReadiness::Ready] {
                terminal_completion(child_exit_success, readiness).await;
            }
        }
    }

    async fn terminal_completion(
        child_exit_success: bool,
        readiness: bcode_provider_auth_models::managed::AuthReadiness,
    ) {
        use bcode_provider_auth_models::managed::{
            AuthNamespace, AuthReadiness, ManagedAuthHandle,
        };
        let (_directory, endpoint, listener) = terminal_socket();
        let session_id = bcode_session_models::SessionId::new();
        let namespace = AuthNamespace {
            plugin_id: "example.native".into(),
            credential_namespace: "/native/config".into(),
        };
        let handle = ManagedAuthHandle {
            daemon_epoch: "boot".into(),
            flow_id: 1,
        };
        let pending = ManagedFlowSnapshot {
            handle: handle.clone(),
            revision: 1,
            phase: ManagedFlowPhase::Pending,
            readiness: AuthReadiness::LoginRequired,
            needs_sensitive_interaction: true,
        };
        let settled = ManagedFlowSnapshot {
            revision: 2,
            phase: ManagedFlowPhase::Settled,
            readiness: readiness.clone(),
            needs_sensitive_interaction: false,
            ..pending.clone()
        };
        let plan = serde_json::json!({
            "schema_version": 1, "namespace": namespace,
            "method": {"method_id": "native-login", "support": "supported", "custody": "native_managed", "execution": "client_terminal", "native_inactivity": "inactive"},
            "executable": "/native/executable", "expected_version": "1.0.0",
            "working_directory": "/native", "arguments": ["login"], "environment": {}
        });
        let observed = settled.clone();
        let server = tokio::spawn(serve_terminal_completion(
            listener, session_id, pending, settled, plan,
        ));
        let stream = bcode_ipc::LocalIpcStream::connect(&endpoint).await.unwrap();
        let mut flow = terminal_flow(stream, session_id, namespace);
        // Exercise the framed lifecycle without executing a native program or taking a terminal.
        let (selection, _) = flow
            .prepare_terminal("native.login/v1".into())
            .await
            .unwrap();
        assert!(flow.begin().await.is_err());
        assert!(flow.cancel().await.is_err());
        assert!(flow.status().await.is_err());
        let (exit_success, snapshot) = flow
            .finish_terminal(&selection, child_exit_success)
            .await
            .unwrap();
        assert_eq!(exit_success, child_exit_success);
        assert_eq!(snapshot, observed);
        assert_eq!(snapshot.readiness, readiness);
        server.await.unwrap();
    }

    async fn serve_terminal_completion(
        listener: bcode_ipc::LocalIpcListener,
        session_id: bcode_session_models::SessionId,
        pending: ManagedFlowSnapshot,
        settled: ManagedFlowSnapshot,
        plan: serde_json::Value,
    ) {
        use bcode_ipc::ManagedSessionResponse as Response;
        let plan: HarnessLoginPlan = serde_json::from_value(plan).unwrap();
        let mut stream = listener.accept().await.unwrap();
        let expect_selection = |request: &ManagedTerminalRequest, interaction: &str| {
            assert_eq!(request.session_id, session_id.into());
            assert_eq!(request.instance_id, "primary");
            assert_eq!(request.interface_id, "native.login/v1");
            assert_eq!(request.handle, pending.handle);
            assert_eq!(request.interaction_id, interaction);
        };
        for step in 0..6 {
            let envelope = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
            let bcode_ipc::Request::ManagedSession { request } =
                bcode_ipc::decode_request(&envelope.payload).unwrap()
            else {
                panic!("only sealed managed auth requests allowed")
            };
            let response = match step {
                0 => {
                    let prepare = request
                        .decode::<endpoint::TerminalPrepareEndpoint>()
                        .unwrap()
                        .request;
                    assert_eq!(prepare.session_id, session_id.into());
                    assert_eq!(prepare.instance_id, "primary");
                    assert_eq!(prepare.interface_id, "native.login/v1");
                    Response::new::<endpoint::TerminalPrepareEndpoint>(&pending)
                }
                1 => {
                    let read = request
                        .decode::<endpoint::TerminalInteractionEndpoint>()
                        .unwrap()
                        .request;
                    expect_selection(&read, "");
                    Response::new::<endpoint::TerminalInteractionEndpoint>(&Some(
                        bcode_plugin_sdk::managed_session::ManagedAuthInteraction {
                            revision: 1,
                            interaction: SensitiveAuthInteraction::NativeHandoff {
                                request_id: "native-request".into(),
                            },
                        },
                    ))
                }
                2 => {
                    let handoff = request
                        .decode::<endpoint::TerminalHandoffEndpoint>()
                        .unwrap()
                        .request;
                    expect_selection(&handoff, "native-request");
                    Response::new::<endpoint::TerminalHandoffEndpoint>(&plan)
                }
                3 => {
                    let reaped = request
                        .decode::<endpoint::TerminalReapedEndpoint>()
                        .unwrap()
                        .request;
                    expect_selection(&reaped, "native-request");
                    Response::new::<endpoint::TerminalReapedEndpoint>(&())
                }
                4 => {
                    let continued = request
                        .decode::<endpoint::TerminalContinueEndpoint>()
                        .unwrap()
                        .request;
                    expect_selection(&continued, "native-request");
                    Response::new::<endpoint::TerminalContinueEndpoint>(&settled)
                }
                _ => {
                    let acknowledged = request
                        .decode::<endpoint::TerminalAcknowledgeEndpoint>()
                        .unwrap()
                        .request;
                    expect_selection(&acknowledged, "native-request");
                    Response::new::<endpoint::TerminalAcknowledgeEndpoint>(&())
                }
            }
            .unwrap();
            let response = bcode_ipc::response_envelope(
                envelope.request_id,
                &bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::ManagedSession { response }),
            )
            .unwrap();
            bcode_ipc::send_envelope(&mut stream, &response)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn invalid_reap_response_never_continues_or_acknowledges() {
        use bcode_provider_auth_models::managed::{AuthNamespace, ManagedAuthHandle};
        let snapshot = ManagedFlowSnapshot {
            handle: ManagedAuthHandle {
                daemon_epoch: "boot".into(),
                flow_id: 1,
            },
            revision: 1,
            phase: ManagedFlowPhase::Settled,
            readiness: bcode_provider_auth_models::managed::AuthReadiness::Ready,
            needs_sensitive_interaction: false,
        };
        for reaped in [
            b"not a frame".to_vec(),
            Vec::new(),
            bcode_ipc::ManagedSessionResponse::new::<endpoint::TerminalContinueEndpoint>(&snapshot)
                .unwrap()
                .frame
                .clone(),
        ] {
            for child_exit_success in [false, true] {
                let (_directory, endpoint, listener) = terminal_socket();
                let session_id = bcode_session_models::SessionId::new();
                let namespace = AuthNamespace {
                    plugin_id: "example.native".into(),
                    credential_namespace: "/native/config".into(),
                };
                let selection = ManagedTerminalRequest {
                    session_id: session_id.into(),
                    instance_id: "primary".into(),
                    handle: ManagedAuthHandle {
                        daemon_epoch: "boot".into(),
                        flow_id: 1,
                    },
                    interaction_id: "native-request".into(),
                    interface_id: "native.login/v1".into(),
                };
                let frame = reaped.clone();
                let server = tokio::spawn(async move {
                    let mut stream = listener.accept().await.unwrap();
                    let envelope = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
                    let bcode_ipc::Request::ManagedSession { request } =
                        bcode_ipc::decode_request(&envelope.payload).unwrap()
                    else {
                        panic!("only sealed managed auth requests allowed")
                    };
                    assert_eq!(request.operation, "terminal-reaped");
                    let response = bcode_ipc::response_envelope(
                        envelope.request_id,
                        &bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::ManagedSession {
                            response: bcode_ipc::ManagedSessionResponse { frame },
                        }),
                    )
                    .unwrap();
                    bcode_ipc::send_envelope(&mut stream, &response)
                        .await
                        .unwrap();
                    // The caller closes after rejection; no continuation or acknowledgement
                    // may be sent merely because its native child exited successfully.
                    assert!(bcode_ipc::recv_envelope(&mut stream).await.is_err());
                });
                let stream = bcode_ipc::LocalIpcStream::connect(&endpoint).await.unwrap();
                let mut flow = terminal_flow(stream, session_id, namespace);
                flow.handle = Some(selection.handle.clone());
                flow.revision = Some(1);
                assert!(
                    flow.finish_terminal(&selection, child_exit_success)
                        .await
                        .is_err()
                );
                drop(flow);
                server.await.unwrap();
            }
        }
    }

    fn terminal_socket() -> (
        tempfile::TempDir,
        bcode_ipc::IpcEndpoint,
        bcode_ipc::LocalIpcListener,
    ) {
        let directory = crate::ipc_test_support::private_directory();
        let socket_directory = directory.path().join("ipc");
        std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
            .create(&socket_directory)
            .unwrap();
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(
            socket_directory.canonicalize().unwrap().join("auth.sock"),
        );
        let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).unwrap();
        (directory, endpoint, listener)
    }

    fn terminal_flow(
        stream: bcode_ipc::LocalIpcStream,
        session_id: bcode_session_models::SessionId,
        namespace: bcode_provider_auth_models::managed::AuthNamespace,
    ) -> ManagedSessionAuthFlow {
        let connection = crate::ClientConnection {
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
        };
        ManagedSessionAuthFlow {
            connection,
            session_id,
            instance_id: "primary".into(),
            namespace,
            custody: bcode_provider_auth_models::managed::AuthCustodyMode::NativeManaged,
            handle: None,
            revision: None,
            uncertain: false,
            begin_attempted: false,
            terminal_attempted: true,
        }
    }
}
