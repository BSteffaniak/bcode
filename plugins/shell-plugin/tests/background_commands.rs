#![cfg(all(feature = "native", unix))]
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! `shell.run` with `background: true` and `shell.job` through the plugin's tool provider, with
//! the host context a daemon supplies and a fake host that accepts job registrations.

/// Runs the job supervisor when this test binary is started as one: the host context names a
/// script that runs only this test as the "Bcode executable".
#[test]
fn supervisor_process() {
    if let Some(record) = std::env::var_os(bcode_shell_plugin::job_supervisor::RECORD_ENV) {
        std::process::exit(bcode_shell_plugin::job_supervisor::supervise(
            std::path::Path::new(&record),
        ));
    }
}

use bcode_plugin_sdk::background_job::contract::v1::BackgroundJob as _;
use bcode_plugin_sdk::background_job::{JobRequest, StatusResponse};
use bcode_plugin_sdk::{
    NativeServiceContext, PluginConfigContext, ProductHostBridge, ServiceBridge,
    ServiceBridgeError, ServiceBridgeRequest, ServiceBridgeResponse, ServiceCancellation,
    ServiceEventEmitter, ServiceRequest,
};
use bcode_shell_plugin::ShellPlugin;
use bcode_tool::contract::v2::Tool as _;
use bcode_tool::{
    ToolHostContextEntry, ToolInvocationDescriptor, ToolInvocationRequest,
    ToolInvocationServiceResolution, ToolPreparationRequest,
};
use bmux_plugin_sdk::author::Call;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Records which invocation registered which job.
#[derive(Debug, Default)]
struct FakeHost {
    registered: Mutex<Vec<(String, String)>>,
}

impl ProductHostBridge for FakeHost {
    fn request(
        &self,
        request: &ServiceBridgeRequest,
    ) -> Result<ServiceBridgeResponse, ServiceBridgeError> {
        let ServiceBridgeRequest::InvokeService(request) = request;
        self.registered.lock().unwrap().push((
            request.invocation_id.clone(),
            request.payload["request"]["job_id"]
                .as_str()
                .unwrap()
                .to_owned(),
        ));
        Ok(ServiceBridgeResponse::Service(
            ToolInvocationServiceResolution::Responded {
                payload: Value::Null,
            },
        ))
    }
}

fn context(host: &Arc<FakeHost>) -> NativeServiceContext {
    NativeServiceContext {
        plugin_id: "bcode.shell".to_owned(),
        request: ServiceRequest {
            interface_id: bcode_tool::contract::INTERFACE_ID_STR.to_owned(),
            operation: bcode_tool::contract::OP_INVOKE_TOOL.as_str().to_owned(),
            payload: Vec::new(),
        },
        // An explicit shell section keeps the user's configuration out of the test.
        config: PluginConfigContext {
            config: json!({"shell": {"env": {"mode": "inherit"}}}),
            ..PluginConfigContext::default()
        },
        events: ServiceEventEmitter::default(),
        cancellation: ServiceCancellation::default(),
        bridge: ServiceBridge::from_owned(
            Arc::clone(host) as Arc<dyn ProductHostBridge>,
            ServiceCancellation::default(),
        ),
        host: bcode_plugin_sdk::InvocationHostPort::default(),
        transient_progress_limits: bcode_plugin_sdk::TransientProgressLimits::default(),
    }
}

struct Session {
    dir: tempfile::TempDir,
    id: &'static str,
    host: Arc<FakeHost>,
}

impl Session {
    /// A script standing in for the Bcode executable: it runs this binary's supervisor test.
    fn supervisor(&self) -> std::path::PathBuf {
        let script = self.dir.path().join("supervisor.sh");
        if !script.exists() {
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\nexec '{}' --exact supervisor_process --nocapture --test-threads=1 -q\n",
                    std::env::current_exe().unwrap().display()
                ),
            )
            .unwrap();
            let mut permissions = std::fs::metadata(&script).unwrap().permissions();
            std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
            std::fs::set_permissions(&script, permissions).unwrap();
        }
        script
    }

    fn host_context(&self) -> Vec<ToolHostContextEntry> {
        vec![
            ToolHostContextEntry {
                schema: bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA.to_owned(),
                schema_version: bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION,
                payload: json!({"working_directory": self.dir.path()}),
            },
            ToolHostContextEntry {
                schema: bcode_tool::TOOL_ARTIFACT_CONTEXT_SCHEMA.to_owned(),
                schema_version: bcode_tool::TOOL_ARTIFACT_CONTEXT_SCHEMA_VERSION,
                payload: json!({"root": self.dir.path().join("artifacts")}),
            },
            bcode_tool::ToolSessionRuntimeContext {
                session_id: self.id.to_owned(),
                ..bcode_tool::ToolSessionRuntimeContext::default()
            }
            .host_context_entry(),
            ToolHostContextEntry {
                schema: bcode_tool::TOOL_BCODE_RUNTIME_CONTEXT_SCHEMA.to_owned(),
                schema_version: bcode_tool::TOOL_BCODE_RUNTIME_CONTEXT_SCHEMA_VERSION,
                payload: serde_json::to_value(bcode_tool::ToolBcodeRuntimeContext {
                    executable: Some(self.supervisor()),
                    cli_directory: None,
                    state_root: self.dir.path().join("state"),
                    session_store: None,
                    config_file: None,
                    session_id: self.id.to_owned(),
                })
                .unwrap(),
            },
        ]
    }

    /// Prepare and invoke one tool call as the daemon does.
    fn call(&self, call_id: &str, tool: &str, arguments: Value) -> (Value, bool) {
        let prepared = futures::executor::block_on(ShellPlugin.prepare_tool(
            &Call::detached(),
            ToolPreparationRequest {
                invocation: ToolInvocationDescriptor {
                    invocation_id: call_id.to_owned(),
                    tool_name: tool.to_owned(),
                    arguments: arguments.clone(),
                },
                host_context: self.host_context(),
            },
        ))
        .expect("preparation");
        let response = futures::executor::block_on(bcode_shell_plugin::invoke_tool_with_context(
            context(&self.host),
            ToolInvocationRequest {
                tool_call_id: call_id.to_owned(),
                name: tool.to_owned(),
                arguments,
                preparation_descriptor: prepared.descriptor,
            },
        ));
        let value = serde_json::from_str(&response.output)
            .unwrap_or_else(|_| Value::String(response.output.clone()));
        (value, response.is_error)
    }
}

fn status(job_id: &str) -> StatusResponse {
    futures::executor::block_on(ShellPlugin.status(
        &Call::detached(),
        JobRequest {
            job_id: job_id.to_owned(),
            artifact_root: None,
        },
    ))
    .expect("status")
}

#[test]
fn background_runs_use_the_session_workspace_artifacts_and_host_registration() {
    let session = Session {
        dir: tempfile::tempdir().unwrap(),
        id: "session-1",
        host: Arc::default(),
    };
    // The command runs until the test releases its gate, so it is still running when
    // starting returns, however slowly a loaded machine starts the supervisor and the shell.
    let gate = session.dir.path().join("finish");
    let (value, is_error) = session.call(
        "call-1",
        "shell.run",
        json!({
            "command": format!(
                "pwd; until [ -e '{}' ]; do sleep 0.01; done; echo finished",
                gate.display()
            ),
            "background": true,
        }),
    );
    assert!(!is_error, "{value}");
    // Starting returned without waiting for the exit.
    assert_eq!(value["state"], "running", "{value}");
    let job_id = value["job_id"].as_str().unwrap().to_owned();
    assert_eq!(status(&job_id), StatusResponse::Running);
    // Logs under the session's artifact directory.
    assert!(
        value["log_path"]
            .as_str()
            .unwrap()
            .starts_with(session.dir.path().join("artifacts").to_str().unwrap())
    );
    // Registered by the invocation that started it.
    assert_eq!(
        *session.host.registered.lock().unwrap(),
        vec![("call-1".to_owned(), job_id.clone())]
    );

    std::fs::write(&gate, b"").unwrap();
    // The host follows it until it exits, then collects its notification once.
    let deadline = Instant::now() + Duration::from_secs(20);
    let exited = loop {
        let state = status(&job_id);
        if state != StatusResponse::Running || Instant::now() > deadline {
            break state;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(
        matches!(&exited, StatusResponse::Exited { notification: Some(notification) }
            if notification.text.contains("exited with status 0")),
        "{exited:?}"
    );

    let (output, is_error) = session.call(
        "call-2",
        "shell.job",
        json!({"job_id": job_id, "action": "output"}),
    );
    assert!(!is_error, "{output}");
    // It ran in the session's workspace.
    let workspace = session.dir.path().canonicalize().unwrap();
    assert_eq!(
        output["output"],
        format!("{}\nfinished\n", workspace.display()),
        "{output}"
    );
    // Another session's handle lookup finds nothing.
    let other = Session {
        dir: tempfile::tempdir().unwrap(),
        id: "session-2",
        host: Arc::default(),
    };
    let (unknown, is_error) = other.call("call-3", "shell.job", json!({"job_id": job_id}));
    assert!(is_error);
    assert_eq!(unknown["state"], "unknown");
}

/// A person's view goes through the same declared services as the host's calls.
#[test]
fn the_plugin_declares_every_service_it_provides() {
    // Building the definition checks the manifest against the provided contracts.
    let _definition = bcode_shell_plugin::plugin_definition();
}
