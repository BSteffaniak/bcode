//! Typed command adapter over the existing plugin invocation and cancellation owners.

use crate::{ServerState, services_application::ServicesApplicationHandle};
use bcode_command::application::{
    CommandApplication, CommandApplicationFailure, CommandCancellationAcknowledgment,
    CommandInvocationOutcome, CommandInvocationRequest, CommandInvocationResult,
};
use bcode_command::contract::client::{InvokeEndpoint, InvokeRequest, ListEndpoint};
use bcode_command::{CommandList, InvokeCommandResponse};
use bcode_plugin_sdk::application::{
    PluginApplication as _, PluginApplicationFailure, PluginServiceContext, PluginServiceResponse,
};
use bcode_session_models::ClientId;
use std::sync::Arc;

/// Verified caller-bound access; lifetime and cancellation remain plugin-owner controlled.
pub struct CommandApplicationHandle<'a> {
    state: &'a Arc<ServerState>,
    client_id: ClientId,
}

impl<'a> CommandApplicationHandle<'a> {
    /// Bind only after the host verifies and registers the caller context.
    #[must_use]
    pub const fn new(state: &'a Arc<ServerState>, client_id: ClientId) -> Self {
        Self { state, client_id }
    }

    async fn invoke(
        &self,
        mut request: CommandInvocationRequest,
    ) -> Result<InvokeCommandResponse, CommandApplicationFailure> {
        if request.command.command_id.len() > 256
            || request.command.args.len() > 1024
            || request
                .command
                .args
                .iter()
                .fold(0usize, |total, (key, value)| {
                    total.saturating_add(key.len()).saturating_add(value.len())
                })
                > 128 * 1024
        {
            return Err(invalid(
                "command_request_too_large",
                "command request exceeds the bounded input allowance",
            ));
        }
        request.command.args = declared_arguments(
            self.state,
            &request.plugin_id,
            &request.command.command_id,
            std::mem::take(&mut request.command.args),
        )?;
        let session_id = request
            .command
            .context
            .as_ref()
            .and_then(bcode_command::CommandInvocationContext::session);
        // Never trust the command payload's claim that its directory is canonical: without a
        // session it must name the client's own directory, or the command is refused.
        // The contextual plugin owner subsequently verifies attachment/ownership, hint
        // agreement, agent, policy, lifetime and invocation identity before dispatch.
        // A command that declared it needs no workspace still runs when the workspace is gone,
        // with a substitute directory and no workspace access; see `resolve_invocation_root`.
        let client_directory = self
            .state
            .client_runtime_context(self.client_id)
            .await
            .and_then(|context| context.working_directory);
        if session_id.is_none() {
            let requested = request
                .command
                .context
                .as_ref()
                .map(bcode_command::CommandInvocationContext::working_directory)
                .filter(|directory| !directory.as_os_str().is_empty());
            for directory in request.launch_root.iter().chain(&requested) {
                crate::plugin_context::check_requested_directory(
                    client_directory.as_deref(),
                    directory,
                )
                .await
                .map_err(|unavailable| root_unavailable(&unavailable))?;
            }
        }
        let directory = crate::plugin_context::resolve_invocation_root(
            self.state,
            client_directory.as_deref(),
            session_id,
            workspace_requirement(self.state, &request.plugin_id, &request.command.command_id),
        )
        .await
        .map_err(|unavailable| root_unavailable(&unavailable))?
        .path;
        let canonical_launch_root = session_id.is_none().then(|| directory.clone());
        // The plugin-context gate attaches the caller's model selection from the
        // authenticated client; the payload never carries one.
        request.command.context = Some(bcode_command::CommandInvocationContext::new(
            session_id, &directory,
        ));
        let payload =
            bcode_plugin_sdk::endpoint_request_payload::<InvokeEndpoint>(&InvokeRequest {
                request: request.command,
            })
            .map_err(|_| {
                invalid(
                    "invalid_command_request",
                    "command request could not be encoded",
                )
            })?;
        if payload.len() > 256 * 1024 {
            return Err(invalid(
                "command_request_too_large",
                "command request exceeds the bounded input allowance",
            ));
        }
        let response = ServicesApplicationHandle::new(self.state, self.client_id)
            .invoke_plugin_service_contextual(
                PluginServiceContext {
                    agent_id: request.agent_id,
                    invocation_id: request.invocation_id,
                    workspace: bcode_plugin_sdk::WorkspaceContext {
                        session_id: session_id.map(|id| id.to_string()),
                        launch_root: canonical_launch_root,
                    },
                    deadline_ms: request.deadline_ms,
                },
                request.plugin_id,
                bcode_command::contract::INTERFACE_ID_STR.to_owned(),
                bcode_command::contract::OP_INVOKE.as_str().to_owned(),
                payload,
            )
            .await
            .map_err(plugin_failure)?;
        decode::<InvokeEndpoint>(response)
    }
}

fn invalid(code: &str, message: &str) -> CommandApplicationFailure {
    CommandApplicationFailure {
        code: code.to_owned(),
        message: message.to_owned(),
    }
}

fn plugin_failure(error: PluginApplicationFailure) -> CommandApplicationFailure {
    CommandApplicationFailure {
        code: error.code,
        message: error.message,
    }
}

fn decode<E: bmux_plugin_sdk::TypedServiceEndpoint>(
    response: PluginServiceResponse,
) -> Result<E::Response, CommandApplicationFailure> {
    if let Some(error) = response.error {
        return Err(CommandApplicationFailure {
            code: error.code,
            message: error.message,
        });
    }
    if response.payload.len() > 1024 * 1024 {
        return Err(invalid(
            "command_response_too_large",
            "command response exceeds the bounded output allowance",
        ));
    }
    bcode_plugin_sdk::decode_endpoint_response_payload::<E>(&response.payload).map_err(|_| {
        invalid(
            "invalid_command_response",
            "command owner returned an invalid typed response",
        )
    })
}

/// A specific, actionable failure for an invocation without a directory to act in. The
/// paths named are the caller's own session and launch directories.
fn root_unavailable(
    unavailable: &crate::plugin_context::InvocationRootUnavailable,
) -> CommandApplicationFailure {
    use crate::plugin_context::{DirectoryProblem, InvocationRootUnavailable};
    let problem = |problem: &DirectoryProblem| match problem {
        DirectoryProblem::NotAbsolute => "is not an absolute path",
        DirectoryProblem::Missing => "no longer exists",
        DirectoryProblem::NotDirectory => "is not a directory",
        DirectoryProblem::Unresolvable => "cannot be resolved",
    };
    let (code, message) = match unavailable {
        InvocationRootUnavailable::SessionNotFound(session) => (
            "command_session_not_found",
            format!("session {session} no longer exists; open another session and retry"),
        ),
        InvocationRootUnavailable::SessionUnreadable(session) => (
            "command_session_unavailable",
            format!(
                "the working directory of session {session} could not be read; retry, or run `bcode session diagnose {session}`"
            ),
        ),
        InvocationRootUnavailable::SessionDirectory { path, problem: kind } => (
            if *kind == DirectoryProblem::Missing {
                "command_working_directory_missing"
            } else {
                "command_working_directory_unavailable"
            },
            format!(
                "this session's working directory {} {}; switch to a session whose directory exists, or restore the directory",
                path.display(),
                problem(kind),
            ),
        ),
        InvocationRootUnavailable::NoClientDirectory => (
            "command_client_directory_unavailable",
            "this client reported no working directory; open a session, or restart bcode from a directory".to_owned(),
        ),
        InvocationRootUnavailable::ClientDirectory { path, problem: kind } => (
            if *kind == DirectoryProblem::Missing {
                "command_launch_directory_missing"
            } else {
                "command_launch_directory_unavailable"
            },
            format!(
                "this client's working directory {} {}; open a session, or restart bcode from an existing directory",
                path.display(),
                problem(kind),
            ),
        ),
        InvocationRootUnavailable::RequestedDirectory { path, problem: kind } => (
            if *kind == DirectoryProblem::Missing {
                "command_requested_directory_missing"
            } else {
                "command_requested_directory_unavailable"
            },
            format!(
                "the command did not run: the requested working directory {} {}",
                path.display(),
                match kind {
                    DirectoryProblem::Missing => "does not exist",
                    kind => problem(kind),
                },
            ),
        ),
        InvocationRootUnavailable::RequestedDirectoryNotAllowed { path, client } => (
            "command_requested_directory_not_allowed",
            format!(
                "the command did not run: this client works in {} and may not run commands in {}; run it from a client started there, or from a session there",
                client.display(),
                path.display(),
            ),
        ),
    };
    CommandApplicationFailure {
        code: code.to_owned(),
        message,
    }
}

/// The registered contributions that run `command_id` of `plugin`.
fn plugin_command_contributions(
    state: &ServerState,
    plugin: &str,
    command_id: &str,
) -> Vec<bcode_command::CommandContribution> {
    [
        bcode_command::CommandSurface::Palette,
        bcode_command::CommandSurface::Slash,
    ]
    .iter()
    .flat_map(|surface| state.plugins.registered_command_contributions(surface))
    .filter(|contribution| {
        matches!(&contribution.action,
            bcode_command::CommandAction::Plugin { plugin_id, command_id: id }
            if plugin_id == plugin && id == command_id)
    })
    .collect()
}

/// `args` as the command declares them; refuses arguments that do not match, with its usage.
fn declared_arguments(
    state: &ServerState,
    plugin: &str,
    command_id: &str,
    args: std::collections::BTreeMap<String, String>,
) -> Result<std::collections::BTreeMap<String, String>, CommandApplicationFailure> {
    let contributions = plugin_command_contributions(state, plugin, command_id);
    // The slash contribution first: its usage is what a user types.
    let Some(contribution) = contributions
        .iter()
        .find(|contribution| contribution.slash_name().is_some())
        .or_else(|| contributions.first())
    else {
        return Ok(args);
    };
    contribution
        .resolve_arguments(args)
        .map_err(|error| invalid("invalid_command_arguments", &error.to_string()))
}

/// Whether the command declared that it acts with its caller's model selection; capturing
/// that selection reads configuration and credential metadata, so only such commands pay.
pub fn wants_caller_execution(state: &ServerState, plugin: &str, command_id: &str) -> bool {
    plugin_command_contributions(state, plugin, command_id)
        .iter()
        .any(|contribution| contribution.caller_execution)
}

/// Whether the command needs its canonical workspace. Only a registered command whose every
/// contribution declared [`bcode_command::CommandWorkspaceRequirement::None`] runs without
/// one; manifest-only and undeclared commands require it.
pub fn workspace_requirement(
    state: &ServerState,
    plugin: &str,
    command_id: &str,
) -> bcode_command::CommandWorkspaceRequirement {
    let contributions = plugin_command_contributions(state, plugin, command_id);
    if !contributions.is_empty()
        && contributions
            .iter()
            .all(|contribution| !contribution.workspace.is_required())
    {
        bcode_command::CommandWorkspaceRequirement::None
    } else {
        bcode_command::CommandWorkspaceRequirement::Required
    }
}

impl CommandApplication for CommandApplicationHandle<'_> {
    async fn list_commands(
        &self,
        plugin_id: String,
    ) -> Result<CommandList, CommandApplicationFailure> {
        let response = ServicesApplicationHandle::new(self.state, self.client_id)
            .invoke_plugin_service(
                plugin_id,
                bcode_command::contract::INTERFACE_ID_STR.to_owned(),
                bcode_command::contract::OP_LIST.as_str().to_owned(),
                bcode_plugin_sdk::endpoint_request_payload::<ListEndpoint>(&()).map_err(|_| {
                    invalid(
                        "invalid_command_request",
                        "command request could not be encoded",
                    )
                })?,
            )
            .await
            .map_err(plugin_failure)?;
        decode::<ListEndpoint>(response)
    }

    async fn invoke_command(&self, request: CommandInvocationRequest) -> CommandInvocationResult {
        let invocation_id = request.invocation_id.clone();
        let outcome = match self.invoke(request).await {
            Ok(response) => CommandInvocationOutcome::Completed(response),
            Err(error)
                if matches!(
                    error.code.as_str(),
                    "invalid_command_response" | "command_response_too_large"
                ) =>
            {
                CommandInvocationOutcome::Unknown(error)
            }
            Err(error) => CommandInvocationOutcome::Failed(error),
        };
        CommandInvocationResult {
            invocation_id,
            outcome,
        }
    }

    async fn cancel_command(
        &self,
        invocation_id: String,
    ) -> Result<CommandCancellationAcknowledgment, CommandApplicationFailure> {
        let accepted = ServicesApplicationHandle::new(self.state, self.client_id)
            .cancel_plugin_service_invocation(invocation_id.clone())
            .await
            .map_err(plugin_failure)?;
        Ok(CommandCancellationAcknowledgment {
            invocation_id,
            accepted,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
    use std::future::Future;

    const BLOCKED_COMMAND_MANIFEST: &str = r#"
id = "test.blocked-command"
name = "Blocked command cancellation fixture"
version = "0.0.1"
[[services]]
interface_id = "commands/v1"
invocation_operations = ["invoke"]
[[command_contributions]]
id = "block"
title = "Block until cancelled"
[runtime]
type = "native"
abi_version = 5
library = "libtest_blocked_command.dylib"
"#;

    static ENTERED_COMMANDS: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);
    static CANCELLED_COMMANDS: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    #[derive(Default)]
    struct BlockedCommand;

    impl Plugin for BlockedCommand {
        fn declare(d: &mut Declarations<Self>) {
            d.provide::<dyn bcode_command::contract::v1::Commands>();
        }
    }

    impl bcode_command::contract::v1::Commands for BlockedCommand {
        fn list(
            &self,
            _cx: &Call,
        ) -> impl Future<Output = author::Result<bcode_command::CommandList>> + Send {
            std::future::ready(Err(author::Error::service("unused", "nothing lists it")))
        }

        /// Runs until the call is cancelled.
        async fn invoke(
            &self,
            cx: &Call,
            _request: bcode_command::InvokeCommandRequest,
        ) -> author::Result<bcode_command::InvokeCommandResponse> {
            ENTERED_COMMANDS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let cancelled = crate::fixture_plugin::cancelled(cx.cancellation());
            if tokio::time::timeout(std::time::Duration::from_secs(12), cancelled)
                .await
                .is_ok()
            {
                CANCELLED_COMMANDS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            Err(author::Error::service("cancelled", "cancelled"))
        }
    }

    fn blocked_command_server(
        directory: &std::path::Path,
    ) -> (
        std::sync::Arc<crate::ServerState>,
        bcode_ipc::IpcEndpoint,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        use std::sync::Arc;
        let plugins = crate::tests::load_test_plugins(
            &bcode_plugin::PluginSelection {
                mode: bcode_plugin::PluginSelectionMode::Explicit,
                enabled: std::collections::BTreeSet::from([
                    "test.blocked-command".into(),
                    "bcode.default-agents".into(),
                ]),
                disabled: std::collections::BTreeSet::new(),
            },
            &[
                bcode_plugin::StaticBundledPlugin::from_definition(
                    BLOCKED_COMMAND_MANIFEST,
                    || {
                        fixture_definition!(
                            BlockedCommand,
                            BLOCKED_COMMAND_MANIFEST,
                            [(
                                bcode_command::contract::SERVICE_DESCRIPTOR,
                                bcode_command::bpdl::SERVICE_PACKAGES
                            )]
                        )
                    },
                ),
                crate::tests::shared_test_plugin(
                    include_str!("../../../plugins/default-agents-plugin/bcode-plugin.toml"),
                    bcode_default_agents_plugin::plugin_definition,
                ),
            ],
        )
        .unwrap();
        let state = Arc::new(crate::tests::test_server_state_with_plugins(
            bcode_session::SessionManager::default(),
            plugins,
        ));
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(directory.join("command.sock"));
        let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let server_state = Arc::clone(&state);
        let server = tokio::spawn(async move {
            let mut tasks = tokio::task::JoinSet::new();
            tokio::pin!(stopped);
            loop {
                tokio::select! {
                    _ = &mut stopped => break,
                    stream = listener.accept() => {
                        let state = Arc::clone(&server_state);
                        let stream = stream.unwrap();
                        tasks.spawn(async move { let _ = crate::handle_client(stream, state).await; });
                    }
                }
            }
            tasks.abort_all();
            while tasks.join_next().await.is_some() {}
        });
        (state, endpoint, stop, server)
    }

    async fn foreign_wire_cancel(endpoint: &bcode_ipc::IpcEndpoint) -> bool {
        use bcode_ipc::{
            Request, Response, ResponsePayload, decode_response, recv_envelope, request_envelope,
            send_envelope,
        };
        let mut stream = bcode_ipc::LocalIpcStream::connect(endpoint).await.unwrap();
        let hello = Request::Hello {
            client_name: "foreign-command-controller".into(),
            runtime_context: None,
            daemon_namespace: bcode_ipc::daemon_namespace(),
            artifact_id: Some(bcode_ipc::ArtifactId::current()),
            build_fingerprint: bcode_ipc::BUILD_FINGERPRINT.into(),
            state_location_id: Some(bcode_ipc::state_location_id()),
        };
        send_envelope(&mut stream, &request_envelope(1, &hello).unwrap())
            .await
            .unwrap();
        let envelope = recv_envelope(&mut stream).await.unwrap();
        assert!(matches!(
            decode_response(&envelope.payload).unwrap(),
            Response::Ok(ResponsePayload::Hello { .. })
        ));
        let cancel = Request::CancelApplicationCommand {
            invocation_id: "active-command".into(),
        };
        send_envelope(&mut stream, &request_envelope(2, &cancel).unwrap())
            .await
            .unwrap();
        let envelope = recv_envelope(&mut stream).await.unwrap();
        assert_eq!(envelope.request_id, 2);
        match decode_response(&envelope.payload).unwrap() {
            Response::Ok(ResponsePayload::ApplicationCommandCancelled { result }) => {
                assert_eq!(result.invocation_id, "active-command");
                result.accepted
            }
            other => panic!("unexpected cancellation reply: {other:?}"),
        }
    }

    #[tokio::test]
    async fn active_typed_command_cancellation_is_same_caller_and_reaches_owner() {
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        let root = crate::tests::test_socket_dir().unwrap();
        let directory = root.path().canonicalize().unwrap();
        let (_state, endpoint, stop, server) = blocked_command_server(&directory);
        let client = bcode_client::BcodeClient::new(endpoint.clone()).with_runtime_context(Some(
            bcode_ipc::ClientRuntimeContext {
                working_directory: Some(directory.clone()),
                ..Default::default()
            },
        ));
        let foreign = bcode_client::BcodeClient::new(endpoint.clone()).with_runtime_context(Some(
            bcode_ipc::ClientRuntimeContext {
                working_directory: Some(directory.clone()),
                ..Default::default()
            },
        ));
        let request = CommandInvocationRequest {
            plugin_id: "test.blocked-command".into(),
            invocation_id: "active-command".into(),
            agent_id: Some("build".into()),
            launch_root: Some(directory),
            deadline_ms: 10_000,
            command: bcode_command::InvokeCommandRequest {
                command_id: "block".into(),
                args: std::collections::BTreeMap::new(),
                context: None,
            },
        };
        let before = ENTERED_COMMANDS.load(Ordering::SeqCst);
        let cancelled_before = CANCELLED_COMMANDS.load(Ordering::SeqCst);
        let invoking = client.clone();
        let invocation = tokio::spawn(async move { invoking.invoke_command(request).await });
        tokio::time::timeout(Duration::from_secs(5), async {
            while ENTERED_COMMANDS.load(Ordering::SeqCst) == before {
                assert!(
                    !invocation.is_finished(),
                    "command must enter the blocked owner before cancellation"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(
            !foreign
                .cancel_command("active-command".into())
                .await
                .unwrap()
                .accepted
        );
        // A real foreign socket must also be fenced, independently of client-local controls.
        assert!(
            !tokio::time::timeout(Duration::from_secs(2), foreign_wire_cancel(&endpoint))
                .await
                .unwrap()
        );
        assert!(!invocation.is_finished());
        let cancellation = tokio::time::timeout(
            Duration::from_secs(2),
            client.cancel_command("active-command".into()),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(cancellation.accepted);
        let result = tokio::time::timeout(Duration::from_secs(2), invocation)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(result.outcome, CommandInvocationOutcome::Failed(ref failure) if failure.code == "plugin_cancelled")
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            while CANCELLED_COMMANDS.load(Ordering::SeqCst) == cancelled_before {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(
            !client
                .cancel_command("active-command".into())
                .await
                .unwrap()
                .accepted
        );
        stop.send(()).unwrap();
        server.await.unwrap();
    }

    #[test]
    fn decoded_command_failure_retains_success_and_effects() {
        let response = InvokeCommandResponse {
            success: false,
            message: Some("owner refusal".to_owned()),
            updated_model: None,
            updated_provider: None,
            updated_thinking: None,
            effects: vec![bcode_command::CommandEffect::AppendText {
                text: "literal λ".to_owned(),
                format: bcode_command::CommandTextFormat::Markdown,
            }],
        };
        let decoded = decode::<InvokeEndpoint>(PluginServiceResponse {
            payload: bmux_plugin_sdk::service_contract::encode_response(
                &bmux_plugin_sdk::encode_service_message(&response).unwrap(),
            ),
            error: None,
        })
        .unwrap();
        assert_eq!(
            decoded, response,
            "adapter must not erase failed response effects"
        );
    }

    #[test]
    fn service_error_wins_over_payload_and_invalid_response_is_secret_safe() {
        let error = decode::<ListEndpoint>(PluginServiceResponse {
            payload: b"invalid-private-payload".to_vec(),
            error: Some(bcode_plugin_sdk::application::PluginServiceError {
                code: "owner_failure".to_owned(),
                message: "owner public diagnostic".to_owned(),
            }),
        })
        .unwrap_err();
        assert_eq!(error.code, "owner_failure");
        assert_eq!(error.message, "owner public diagnostic");
        let invalid = decode::<ListEndpoint>(PluginServiceResponse {
            payload: b"invalid-private-payload".to_vec(),
            error: None,
        })
        .unwrap_err();
        assert_eq!(invalid.code, "invalid_command_response");
        assert!(!invalid.message.contains("private-payload"));
    }
}
