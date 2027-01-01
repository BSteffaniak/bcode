use crate::background::JobHost;
use crate::invocation_input::Inputs;
use bcode_config::{
    ShellToolConfig, ShellToolEnvAutoFallback, ShellToolEnvConfig, ShellToolEnvMode,
    ShellToolOutputConfig, ShellToolPreludeGateTarget, default_config_paths_from_with_environment,
    load_config_from_paths_with_environment,
};
use bcode_plugin_sdk::background_job::view_contract;
use bcode_plugin_sdk::path::display;
use bcode_plugin_sdk::prelude::*;
use bcode_tool::{
    TOOL_ARTIFACT_OUTPUT_LINES_KEY, ToolArtifact, ToolArtifactRef, ToolContributionArtifact,
    ToolDefinition, ToolInvocationLifecycleEvent, ToolInvocationLifecycleStage,
    ToolInvocationRequest, ToolInvocationResponse, ToolInvocationResult, ToolList,
};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use contracts::{
    DEFAULT_SHELL_TIMEOUT_MS, MAX_FOREGROUND_TIMEOUT_MS, SHELL_INVOCATION_INPUT_SCHEMA,
    SHELL_RECORDING_CONTENT_TYPE, SHELL_RECORDING_REF_KEY, SHELL_RUN_SCHEMA, SHELL_RUN_TOOL_NAME,
    SHELL_SCHEMA_VERSION, ShellInvocationAction, ShellLiveRecordingPayload, ShellRunArguments,
    ShellRunEnvMode, ShellRunResult, TERMINAL_PTY_STREAM_CONTENT_TYPE, TERMINAL_PTY_STREAM_REF_KEY,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

const DEFAULT_TERMINAL_COLUMNS: u16 = 120;
const DEFAULT_TERMINAL_ROWS: u16 = 30;
const DEFAULT_MAX_OUTPUT_BYTES: usize = 10 * 1024 * 1024;
const MAX_INLINE_TERMINAL_OUTPUT_BYTES: usize = 16 * 1024;
const DAEMON_PRIVATE_ENV_VARS: &[&str] = &[
    "BCODE_IPC_ENDPOINT",
    "BCODE_IPC_ENDPOINT_NAMESPACE",
    "BCODE_DAEMON_LOG",
    "BCODE_EXECUTABLE_DIGEST",
    // Set again for the commands of a daemon that has one; an inherited one is another daemon's.
    "BCODE_EXECUTABLE",
    // GitHub's request token grants OIDC minting authority, not model access.
    // Never pass that authority to repository or model-generated commands.
    "ACTIONS_ID_TOKEN_REQUEST_TOKEN",
    "ACTIONS_ID_TOKEN_REQUEST_URL",
    // Publication belongs outside repository/model-generated shell execution.
    "GITHUB_TOKEN",
    "GH_TOKEN",
];

const SHELL_PLUGIN_ID: &str = "bcode.shell";

/// shell plugin.
#[derive(Default)]
pub struct ShellPlugin;

impl Plugin for ShellPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn bcode_tool::contract::v2::Tool>()
            .provide::<dyn bcode_workflow_models::contract::step::v1::WorkflowStep>()
            .provide::<dyn bcode_plugin_sdk::background_job::contract::v1::BackgroundJob>()
            .provide::<dyn view_contract::v1::BackgroundJobView>();
    }
    // Background jobs are durable: they outlive the plugin and the daemon, so deactivation
    // stops nothing.
}

/// The shell tools. Each invocation runs with the host-resolved product context of its call:
/// the same policy, sandboxing, environment and authorization checks as every packaging.
impl bcode_tool::contract::v2::Tool for ShellPlugin {
    fn list_tools(&self, _cx: &Call) -> impl Future<Output = author::Result<ToolList>> + Send {
        std::future::ready(Ok(list_tools()))
    }

    fn prepare_tool(
        &self,
        _cx: &Call,
        request: bcode_tool::ToolPreparationRequest,
    ) -> impl Future<Output = author::Result<bcode_tool::ToolPreparationResponse>> + Send {
        std::future::ready(prepare_shell_tool(&request).map_err(author::Error::from))
    }

    async fn invoke_tool(
        &self,
        cx: &Call,
        request: ToolInvocationRequest,
        events: ToolEventSink,
        _cancellation: bmux_plugin_sdk::ServiceCancellation,
    ) -> author::Result<ToolInvocationResponse> {
        Ok(run_tool(product_invocation(cx)?, events, request).await)
    }
}

/// `shell.exec` workflow steps.
impl bcode_workflow_models::contract::step::v1::WorkflowStep for ShellPlugin {
    fn describe(
        &self,
        _cx: &Call,
    ) -> impl Future<
        Output = author::Result<bcode_workflow_models::contract::step::StepKindsDescription>,
    > + Send {
        std::future::ready(Ok(crate::workflow_step::describe()))
    }

    fn run(
        &self,
        cx: &Call,
        request: bcode_workflow_models::contract::step::StepRunRequest,
    ) -> impl Future<Output = author::Result<bcode_workflow_models::contract::step::StepRunResponse>>
    + Send {
        let response = crate::workflow_step::jobs().run(&request, |cwd, inherited| {
            // A call that did not arrive through a host has no delivered configuration.
            let delivered = if cx.host().is_some() {
                bcode_plugin_sdk::definition::product_invocation(cx)
                    .map_err(|error| error.message)?
                    .config
            } else {
                bcode_plugin_sdk::PluginConfigContext::default()
            };
            effective_shell_config(&delivered, Some(cwd))
                .and_then(|config| private_step_environment(&config.remove_env, inherited))
        });
        std::future::ready(Ok(response))
    }

    fn abort(
        &self,
        _cx: &Call,
        request: bcode_workflow_models::contract::step::StepAbortRequest,
    ) -> impl Future<Output = author::Result<()>> + Send {
        crate::workflow_step::jobs().abort(&request);
        std::future::ready(Ok(()))
    }
}

/// Status and termination of background shell jobs.
impl bcode_plugin_sdk::background_job::contract::v1::BackgroundJob for ShellPlugin {
    fn status(
        &self,
        _cx: &Call,
        request: bcode_plugin_sdk::background_job::JobRequest,
    ) -> impl Future<Output = author::Result<bcode_plugin_sdk::background_job::StatusResponse>> + Send
    {
        std::future::ready(Ok(crate::background::jobs().status(&request)))
    }

    fn terminate(
        &self,
        _cx: &Call,
        request: bcode_plugin_sdk::background_job::JobRequest,
    ) -> impl Future<Output = author::Result<bcode_plugin_sdk::background_job::TerminateResponse>> + Send
    {
        std::future::ready(Ok(crate::background::jobs().terminate(&request)))
    }
}

/// Background shell jobs as a person sees them.
impl view_contract::v1::BackgroundJobView for ShellPlugin {
    fn list(
        &self,
        _cx: &Call,
        request: view_contract::ListRequest,
    ) -> impl Future<Output = author::Result<view_contract::ListResponse>> + Send {
        std::future::ready(Ok(crate::background::jobs().list_for_user(&request)))
    }

    fn read(
        &self,
        _cx: &Call,
        request: view_contract::ReadRequest,
    ) -> impl Future<Output = author::Result<view_contract::ReadResponse>> + Send {
        std::future::ready(Ok(crate::background::jobs().read_for_user(&request)))
    }

    async fn stop(
        &self,
        _cx: &Call,
        request: view_contract::StopRequest,
    ) -> author::Result<view_contract::StopResponse> {
        // It waits seconds for a job that ends slowly.
        author::blocking("stop background job", move || {
            crate::background::jobs().stop_for_user(&request)
        })
        .await
    }
}

/// Run one prepared tool call with the settings, host and cancellation of `context`: what the
/// `tool/v2` provider does with those of its call. Tests supply their own.
#[doc(hidden)]
pub async fn run_tool(
    context: ProductInvocationContext,
    events: ToolEventSink,
    request: ToolInvocationRequest,
) -> ToolInvocationResponse {
    let host = context.host.clone();
    let cancellation = context.cancellation.clone();
    let takes_input = host.is_available() && request.name == SHELL_RUN_TOOL_NAME;
    invocation_input::run(host, cancellation, takes_input, move |inputs, jobs| {
        invoke_tool(&context, events, request, &StdMutex::new(inputs), jobs)
    })
    .await
    .unwrap_or_else(|error| ToolInvocationResponse {
        output: error,
        is_error: true,
        content: Vec::new(),
        full_output: None,
        result: None,
    })
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct ShellPreparationDescriptor {
    #[serde(default)]
    workspace_root: Option<PathBuf>,
    #[serde(default)]
    artifact_root: Option<PathBuf>,
    #[serde(default)]
    bcode_runtime: Option<bcode_tool::ToolBcodeRuntimeContext>,
    /// Session that owns the invocation; scopes background jobs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    timeout_ms: u64,
}

impl ShellPreparationDescriptor {
    /// Whether a foreground command with this time limit runs as a background job instead: the
    /// limit is above [`MAX_FOREGROUND_TIMEOUT_MS`] and the host provided what a job needs.
    const fn too_long_for_foreground(&self) -> bool {
        self.timeout_ms > MAX_FOREGROUND_TIMEOUT_MS
            && self.session_id.is_some()
            && self.artifact_root.is_some()
            && matches!(&self.bcode_runtime, Some(runtime) if runtime.executable.is_some())
    }
}

fn shell_preparation_descriptor(
    preparation: &bcode_tool::ToolPreparationRequest,
) -> Result<ShellPreparationDescriptor, String> {
    let timeout_ms = preparation
        .invocation
        .arguments
        .get("timeout_ms")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(DEFAULT_SHELL_TIMEOUT_MS);
    Ok(ShellPreparationDescriptor {
        workspace_root: shell_context_path(
            preparation,
            bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA,
            bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION,
            "working_directory",
        )?,
        artifact_root: shell_context_path(
            preparation,
            bcode_tool::TOOL_ARTIFACT_CONTEXT_SCHEMA,
            bcode_tool::TOOL_ARTIFACT_CONTEXT_SCHEMA_VERSION,
            "root",
        )?,
        bcode_runtime: shell_bcode_runtime_context(preparation)?,
        session_id: bcode_tool::ToolSessionRuntimeContext::from_host_context(
            &preparation.host_context,
        )
        .map(|context| context.session_id),
        timeout_ms,
    })
}

fn shell_context_path(
    preparation: &bcode_tool::ToolPreparationRequest,
    schema: &str,
    expected_version: u32,
    field: &str,
) -> Result<Option<PathBuf>, String> {
    let mut matching = preparation
        .host_context
        .iter()
        .filter(|entry| entry.schema == schema);
    let Some(entry) = matching.next() else {
        return Ok(None);
    };
    if matching.next().is_some() {
        return Err(format!("duplicate Shell host context for {schema}"));
    }
    if entry.schema_version != expected_version {
        return Err(format!(
            "unsupported Shell host context version for {schema}: {}; expected {expected_version}",
            entry.schema_version
        ));
    }
    let path = entry
        .payload
        .get(field)
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| format!("Shell host context {schema} field {field} is missing"))?;
    let path = PathBuf::from(path);
    if !path.is_absolute() {
        return Err(format!(
            "Shell host context {schema} field {field} must be absolute"
        ));
    }
    Ok(Some(path))
}

/// The exact Bcode runtime serving the invocation, when the host provides one.
///
/// Paths must be absolute: a relative path would resolve against the command's working
/// directory and could select a different Bcode.
fn shell_bcode_runtime_context(
    preparation: &bcode_tool::ToolPreparationRequest,
) -> Result<Option<bcode_tool::ToolBcodeRuntimeContext>, String> {
    let schema = bcode_tool::TOOL_BCODE_RUNTIME_CONTEXT_SCHEMA;
    let mut matching = preparation
        .host_context
        .iter()
        .filter(|entry| entry.schema == schema);
    let Some(entry) = matching.next() else {
        return Ok(None);
    };
    if matching.next().is_some() {
        return Err(format!("duplicate Shell host context for {schema}"));
    }
    if entry.schema_version != bcode_tool::TOOL_BCODE_RUNTIME_CONTEXT_SCHEMA_VERSION {
        return Err(format!(
            "unsupported Shell host context version for {schema}: {}; expected {}",
            entry.schema_version,
            bcode_tool::TOOL_BCODE_RUNTIME_CONTEXT_SCHEMA_VERSION
        ));
    }
    let context: bcode_tool::ToolBcodeRuntimeContext =
        serde_json::from_value(entry.payload.clone())
            .map_err(|error| format!("invalid Shell host context {schema}: {error}"))?;
    let paths = [
        context.executable.as_deref(),
        context.cli_directory.as_deref(),
        Some(context.state_root.as_path()),
        context.session_store.as_deref(),
        context.config_file.as_deref(),
    ];
    if paths.into_iter().flatten().any(|path| !path.is_absolute()) {
        return Err(format!(
            "Shell host context {schema} paths must be absolute"
        ));
    }
    Ok(Some(context))
}

/// Environment that makes `bcode` in a command reach the runtime serving the invocation.
///
/// The CLI directory is placed first on `PATH` so a bare `bcode` resolves to the exact
/// executable; the state root, session store, configuration file and session are exported
/// for commands that build their own invocation. A daemon without an executable of its own
/// exports only those, so that a `bcode` found on `PATH` uses the state of the daemon.
fn bcode_runtime_environment(
    runtime: &bcode_tool::ToolBcodeRuntimeContext,
    inherited_path: Option<std::ffi::OsString>,
) -> Vec<(&'static str, std::ffi::OsString)> {
    let mut environment = vec![
        (
            "BCODE_STATE_DIR",
            runtime.state_root.clone().into_os_string(),
        ),
        ("BCODE_SESSION_ID", runtime.session_id.clone().into()),
    ];
    // It outranks the state root, so an inherited one would lead to the sessions of another daemon.
    if let Some(session_store) = &runtime.session_store {
        environment.push((
            "BCODE_SESSION_STORE_DIR",
            session_store.clone().into_os_string(),
        ));
    }
    if let Some(executable) = &runtime.executable {
        environment.push(("BCODE_EXECUTABLE", executable.clone().into_os_string()));
    }
    if let Some(config_file) = &runtime.config_file {
        environment.push((
            bcode_config::BCODE_CONFIG_ENV,
            config_file.clone().into_os_string(),
        ));
    }
    if let Some(cli_directory) = &runtime.cli_directory {
        let inherited = inherited_path.unwrap_or_default();
        let path = std::env::join_paths(
            std::iter::once(cli_directory.clone()).chain(std::env::split_paths(&inherited)),
        );
        if let Ok(path) = path {
            environment.push(("PATH", path));
        }
    }
    environment
}

fn prepare_shell_tool(
    preparation: &bcode_tool::ToolPreparationRequest,
) -> Result<bcode_tool::ToolPreparationResponse, ServiceResponse> {
    let (definition, requires_permission, identity, operation) =
        match preparation.invocation.tool_name.as_str() {
            SHELL_RUN_TOOL_NAME => (
                shell_tool_definition(),
                true,
                shell_policy_identity(),
                shell_policy_operation(preparation),
            ),
            crate::background::SHELL_JOB_TOOL_NAME => {
                let mutates = serde_json::from_value::<crate::background::JobArguments>(
                    preparation.invocation.arguments.clone(),
                )
                .map_or(true, |arguments| arguments.action.mutates());
                (
                    shell_job_tool_definition(),
                    mutates,
                    shell_job_policy_identity(),
                    if mutates {
                        bcode_plugin_sdk::ToolPolicyOperation::Mutating
                    } else {
                        bcode_plugin_sdk::ToolPolicyOperation::ReadOnly
                    },
                )
            }
            other => {
                return Err(ServiceResponse::error(
                    "invalid_preparation",
                    format!("tool not found during preparation: {other}"),
                ));
            }
        };
    let descriptor = match shell_preparation_descriptor(preparation) {
        Ok(descriptor) => descriptor,
        Err(message) => return Err(ServiceResponse::error("invalid_preparation", message)),
    };
    match bcode_agent_profile::prepare_tool_policy_with_operation(
        preparation,
        &definition,
        requires_permission,
        identity,
        operation,
    ) {
        Ok(mut response) => {
            response.descriptor = match serde_json::to_value(descriptor) {
                Ok(descriptor) => descriptor,
                Err(error) => {
                    return Err(ServiceResponse::error(
                        "invalid_preparation",
                        error.to_string(),
                    ));
                }
            };
            Ok(response)
        }
        Err(message) => Err(ServiceResponse::error("invalid_preparation", message)),
    }
}

fn shell_policy_identity() -> bcode_plugin_sdk::ToolPolicyIdentity {
    bcode_plugin_sdk::ToolPolicyIdentity {
        aliases: Vec::new(),
        compatibility_aliases: vec![bcode_tool::ToolCompatibilityAlias::new("claude", "Bash")],
        capabilities: vec!["shell.run".to_string(), "process.execute".to_string()],
        permission_category: Some("command".to_string()),
    }
}

/// `shell.job` reaches only the session's own background commands, which `shell.run` was
/// authorized to start; terminating one is the only mutation. It has no command text, so
/// command-category rules (which match command patterns) do not apply to it.
fn shell_job_policy_identity() -> bcode_plugin_sdk::ToolPolicyIdentity {
    bcode_plugin_sdk::ToolPolicyIdentity {
        aliases: Vec::new(),
        compatibility_aliases: Vec::new(),
        capabilities: vec![crate::background::SHELL_JOB_TOOL_NAME.to_string()],
        permission_category: None,
    }
}

/// The directory that redirections are relative to if the call asks for one: relative to the
/// workspace if it is inside, else absolute.
fn redirection_directory(request: &bcode_tool::ToolPreparationRequest) -> Option<PathBuf> {
    let cwd = request.invocation.arguments.get("cwd")?.as_str()?;
    let root = shell_preparation_descriptor(request)
        .ok()
        .and_then(|descriptor| descriptor.workspace_root);
    let cwd = Path::new(cwd);
    let directory = root
        .and_then(|root| cwd.strip_prefix(root).ok())
        .unwrap_or(cwd)
        .components()
        .filter(|part| *part != std::path::Component::CurDir)
        .collect::<PathBuf>();
    (!directory.as_os_str().is_empty()).then_some(directory)
}

/// Declare the files of redirections as seen from the workspace, as the policy reads them, when
/// the command runs in another `directory`.
fn place_redirections(
    analysis: &mut bcode_shell_command_analysis_models::ShellAnalysis,
    directory: &Path,
) {
    use bcode_shell_command_analysis_models::ShellRedirectionKind;
    for redirection in &mut analysis.redirections {
        if matches!(
            redirection.kind,
            ShellRedirectionKind::Input
                | ShellRedirectionKind::OutputTruncate
                | ShellRedirectionKind::OutputAppend
                | ShellRedirectionKind::InputOutput
        ) && let Some(path) = &mut redirection.static_path
        {
            *path = directory.join(&*path).to_string_lossy().into_owned();
        }
    }
}

fn shell_policy_operation(
    request: &bcode_tool::ToolPreparationRequest,
) -> bcode_plugin_sdk::ToolPolicyOperation {
    let command = request
        .invocation
        .arguments
        .get("command")
        .and_then(serde_json::Value::as_str)
        .map(ToString::to_string);
    let (analysis, analysis_error) = command.as_ref().map_or_else(
        || {
            (
                None,
                Some(bcode_shell_command_analysis_models::ShellAnalysisError {
                    kind: bcode_shell_command_analysis_models::ShellAnalysisErrorKind::Parser,
                    message: "shell.run command is missing or is not a string".to_owned(),
                    dialect: bcode_shell_command_analysis_models::ShellDialect::Posix,
                    span: None,
                }),
            )
        },
        |command| match bcode_shell_command_analysis::analyze(
            &bcode_shell_command_analysis_models::ShellAnalysisRequest::posix(command),
        ) {
            Ok(mut analysis) => {
                if let Some(directory) = redirection_directory(request) {
                    place_redirections(&mut analysis, &directory);
                }
                (Some(analysis), None)
            }
            Err(error) => (None, Some(error)),
        },
    );
    bcode_plugin_sdk::ToolPolicyOperation::Command {
        command,
        analysis,
        analysis_error,
    }
}

fn shell_tool_definition() -> ToolDefinition {
    ToolDefinition {
                name: SHELL_RUN_TOOL_NAME.to_owned(),
                description: "Run a non-interactive shell command in pseudo-terminal mode. Commands must complete without user input: avoid editors, REPLs, watchers, pagers, and prompts; use non-interactive flags and disable paging (for example, `git --no-pager`). Interactive commands will time out. Write program names directly rather than through a variable (`rustfmt --check`, not `\"$fmt\" --check`): a command whose program is unknown cannot be matched to permission rules and stops for approval. The PTY closes when the command exits, sending SIGHUP to remaining processes in its session/process group—`nohup` alone does not keep backgrounded descendants alive, and inherited PTY stdio keeps capture open until timeout. When direnv loads a project `.envrc`, loading uses `[tools.shell.env] load_timeout_ms` before the command's own `timeout_ms` starts; pass `env_mode: \"inherit\"` to visibly skip direnv for one call instead of setting `cwd` outside the checkout. For long builds, test runs, or servers, set `background: true` (on hosts supporting jobs, timeout_ms above 30000 selects this mode before launch): the command starts as a job (own process group, stdin closed, output to a log file) and the call returns at once with a job_id, the log path and the first output; with background, timeout_ms is optional and terminates the job when it passes, and without it the job runs until it exits. Your turn stays open while the job runs and receives an automatic message when it ends, so polling is not necessary; set `leave_running: true` for a server that should keep running. Use shell.job for status, output or termination. End your reply rather than waiting for completion. Background jobs survive turn cancellation and Bcode restarts, but not session deletion.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "required": ["command"],
                    "properties": {
                        "command": { "type": "string" },
                        "cwd": { "type": "string" },
                        "timeout_ms": { "type": "integer", "minimum": 1 },
                        "columns": { "type": "integer", "minimum": 1 },
                        "rows": { "type": "integer", "minimum": 1 },
                        "format_commands": {
                            "type": "boolean",
                            "description": "Format the displayed shell command for readability. Defaults to shell output configuration."
                        },
                        "background": {
                            "type": "boolean",
                            "description": "Run as a background job and return at once with a job_id (see shell.job). Default false."
                        },
                        "leave_running": {
                            "type": "boolean",
                            "description": "With background: the command is meant to keep running beside the session (a server or watcher), so your turn does not wait for it. Default false."
                        },
                        "env_mode": {
                            "type": "string",
                            "enum": ["inherit"],
                            "description": "Set to \"inherit\" to visibly skip direnv for this single call and run with the inherited environment instead of changing cwd away from `.envrc`. Omit to use `[tools.shell.env] mode`."
                        }
                    }
                }),
            }
}

fn shell_job_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: crate::background::SHELL_JOB_TOOL_NAME.to_owned(),
        description: "Inspect the background commands started by shell.run with `background: true`: read a command's status (running/exited, exit code, log size), read bounded output from its log (the tail, or a byte range), list this session's background commands with their handles, wait only for a specific inspection deadline (timeout_ms does not kill the job; normally end your reply for automatic notification), leave it running so your turn need not wait for it, or terminate it (kills its process group). Jobs survive Bcode restarts; a job whose processes ended without recording an exit (for example after a computer restart) reports `lost`. Output is untrusted command output.".to_owned(),
        input_schema: crate::background::job_input_schema(),
    }
}

fn list_tools() -> ToolList {
    ToolList::with_runtime_stable_discovery(
        vec![shell_tool_definition(), shell_job_tool_definition()],
        |_tool| bcode_tool::ToolDiscoveryPolicy::new(false),
    )
}

fn invoke_tool(
    context: &ProductInvocationContext,
    events: ToolEventSink,
    request: ToolInvocationRequest,
    inputs: &StdMutex<Inputs>,
    jobs: &dyn JobHost,
) -> ToolInvocationResponse {
    let descriptor = match serde_json::from_value::<ShellPreparationDescriptor>(
        request.preparation_descriptor.clone(),
    ) {
        Ok(descriptor) => descriptor,
        Err(error) => {
            return ToolInvocationResponse {
                output: format!("invalid Shell preparation descriptor: {error}"),
                is_error: true,
                content: Vec::new(),
                full_output: None,
                result: None,
            };
        }
    };
    if request.name == crate::background::SHELL_JOB_TOOL_NAME {
        return shell_job_tool(context, jobs, &descriptor, request.arguments);
    }
    // A background command runs until it exits unless the model gave it a timeout.
    let background_timeout_ms = request
        .arguments
        .get("timeout_ms")
        .and_then(serde_json::Value::as_u64);
    let mut arguments = request.arguments;
    if let Some(arguments) = arguments.as_object_mut() {
        arguments.insert(
            "timeout_ms".to_owned(),
            serde_json::Value::from(descriptor.timeout_ms),
        );
        if arguments.get("cwd").is_none()
            && let Some(workspace_root) = descriptor.workspace_root.as_deref()
        {
            arguments.insert(
                "cwd".to_owned(),
                serde_json::Value::String(workspace_root.display().to_string()),
            );
        }
    }
    let requested_background = arguments
        .get("background")
        .and_then(serde_json::Value::as_bool)
        == Some(true);
    // A turn hears nothing while a foreground command runs, so a long one runs as a job.
    if request.name == SHELL_RUN_TOOL_NAME
        && (requested_background || descriptor.too_long_for_foreground())
    {
        return run_background_shell_tool(
            context,
            jobs,
            arguments,
            background_timeout_ms,
            &descriptor,
        );
    }
    let primary_presentation = Arc::new(StdMutex::new(context.primary_presentation(
        &events,
        SHELL_PLUGIN_ID,
        &request.tool_call_id,
        "bcode.tool.request.shell.run",
        SHELL_SCHEMA_VERSION,
    )));
    if let Ok(mut presentation) = primary_presentation.lock() {
        let _ = on_this_thread(presentation.replace(&arguments));
    }
    match request.name.as_str() {
        "shell.run" => run_shell_tool(
            context,
            events,
            &request.tool_call_id,
            arguments,
            descriptor.workspace_root.as_deref(),
            TerminalRunPaths {
                session_cwd: descriptor.workspace_root.as_deref(),
                artifact_dir: descriptor.artifact_root.as_deref(),
                bcode_runtime: descriptor.bcode_runtime.as_ref(),
                inputs: Some(inputs),
                primary_presentation: Some(Arc::clone(&primary_presentation)),
            },
        ),
        _ => ToolInvocationResponse {
            output: format!("unknown shell tool: {}", request.name),
            is_error: true,
            content: Vec::new(),
            full_output: None,
            result: None,
        },
    }
}

fn shell_job_tool(
    context: &ProductInvocationContext,
    jobs: &dyn JobHost,
    descriptor: &ShellPreparationDescriptor,
    arguments: serde_json::Value,
) -> ToolInvocationResponse {
    let error = |output: String| ToolInvocationResponse {
        output,
        is_error: true,
        content: Vec::new(),
        full_output: None,
        result: None,
    };
    let arguments = match serde_json::from_value::<crate::background::JobArguments>(arguments) {
        Ok(arguments) => arguments,
        Err(message) => return error(message.to_string()),
    };
    let Some(session_id) = descriptor.session_id.as_deref() else {
        return error(
            "shell.job needs the invoking session, which the host did not provide".into(),
        );
    };
    let cancellation = context.cancellation.clone();
    crate::background::jobs().job_tool(
        session_id,
        descriptor.artifact_root.as_deref(),
        jobs,
        &arguments,
        &move || cancellation.is_cancelled(),
    )
}

/// Start `shell.run` as a background job, which `background: true` or a time limit too long for
/// the foreground asks for: the same command, working directory and
/// environment as a foreground run, as a job that outlives the invocation.
fn run_background_shell_tool(
    context: &ProductInvocationContext,
    jobs: &dyn JobHost,
    arguments: serde_json::Value,
    timeout_ms: Option<u64>,
    descriptor: &ShellPreparationDescriptor,
) -> ToolInvocationResponse {
    let error = |output: String| ToolInvocationResponse {
        output,
        is_error: true,
        content: Vec::new(),
        full_output: None,
        result: None,
    };
    let arguments = match serde_json::from_value::<ShellRunArguments>(arguments) {
        Ok(arguments) => arguments,
        Err(message) => return error(message.to_string()),
    };
    if arguments.command.trim().is_empty() {
        return error("command must not be empty".to_owned());
    }
    let (Some(session_id), Some(artifact_dir)) = (
        descriptor.session_id.as_deref(),
        descriptor.artifact_root.as_deref(),
    ) else {
        return error(
            "background commands keep their log and state in the session's artifact directory, which this host did not provide (sessions kept only in memory, as in tests, have none); run the command in the foreground"
                .to_owned(),
        );
    };
    let Some(supervisor) = descriptor
        .bcode_runtime
        .as_ref()
        .and_then(|runtime| runtime.executable.clone())
    else {
        return error(
            "background commands are supervised by the Bcode executable serving the session, which this host did not provide; run the command in the foreground"
                .to_owned(),
        );
    };
    let cwd = resolve_effective_cwd(&arguments, descriptor.workspace_root.as_deref());
    let shell_config = match effective_shell_config(&context.config, cwd.as_deref()) {
        Ok(config) => config,
        Err(message) => return error(message),
    };
    let private_env = private_shell_environment(&shell_config.remove_env);
    let runtime_env = descriptor
        .bcode_runtime
        .as_ref()
        .map_or_default(|runtime| bcode_runtime_environment(runtime, std::env::var_os("PATH")));
    let plan = match plan_shell_environment(
        cwd.as_deref(),
        shell_config.env,
        arguments.env_mode,
        std::ffi::OsStr::new("direnv"),
    ) {
        Ok(plan) => plan,
        Err(message) => return error(message),
    };
    let (direnv, environment_notice) = match plan {
        ShellEnvironmentPlan::Inherit { environment_notice } => (None, environment_notice),
        ShellEnvironmentPlan::LoadDirenv(job_load) => (Some(job_load), None),
    };
    let leave_running = arguments.leave_running == Some(true);
    let spawn = crate::background::Spawn {
        program: shell_program().to_owned(),
        args: shell_args(&arguments.command),
        command: arguments.command,
        cwd,
        remove_env: private_env
            .into_iter()
            .map(std::ffi::OsString::from)
            .collect(),
        set_env: runtime_env
            .into_iter()
            .map(|(key, value)| (std::ffi::OsString::from(key), value))
            .collect(),
        environment_notice,
        direnv,
        timeout_ms,
        moved_from_foreground: arguments.background != Some(true),
        supervisor,
    };
    let cancellation = context.cancellation.clone();
    crate::background::jobs().start(
        &crate::background::Owner {
            session_id,
            host: jobs,
            artifact_dir,
            holds_turn: !leave_running,
        },
        &spawn,
        shell_config.background.into(),
        &move || cancellation.is_cancelled(),
    )
}

fn run_shell_tool(
    context: &ProductInvocationContext,
    events: ToolEventSink,
    tool_call_id: &str,
    arguments: serde_json::Value,
    session_cwd: Option<&std::path::Path>,
    paths: TerminalRunPaths<'_>,
) -> ToolInvocationResponse {
    let arguments = match serde_json::from_value::<ShellRunArguments>(arguments) {
        Ok(arguments) => arguments,
        Err(error) => {
            return ToolInvocationResponse {
                output: error.to_string(),
                is_error: true,
                content: Vec::new(),
                full_output: None,
                result: None,
            };
        }
    };
    if arguments.command.trim().is_empty() {
        return ToolInvocationResponse {
            output: "command must not be empty".to_string(),
            is_error: true,
            content: Vec::new(),
            full_output: None,
            result: None,
        };
    }
    let arguments_json = serde_json::to_value(&arguments).unwrap_or_else(|_| json!({}));
    let explicit_shell_config = match context.config.config.get("shell") {
        Some(value) => match serde_json::from_value::<ShellToolConfig>(value.clone()) {
            Ok(config) => Some(config),
            Err(_) => {
                return ToolInvocationResponse {
                    output: "invalid host-delivered shell configuration".to_string(),
                    is_error: true,
                    content: Vec::new(),
                    full_output: None,
                    result: None,
                };
            }
        },
        None => None,
    };
    run_terminal_shell_command_with_config(
        events,
        &context.cancellation,
        context.transient_progress_limits,
        tool_call_id,
        &arguments,
        arguments_json,
        TerminalRunPaths {
            session_cwd,
            ..paths
        },
        explicit_shell_config.as_ref(),
    )
}

/// Model-visible shell result. Metadata precedes `output` so that every indicator is
/// read before the (possibly shortened) text it describes.
#[derive(Debug, Serialize)]
struct TerminalCommandOutput {
    mode: &'static str,
    exit_code: Option<i32>,
    timed_out: bool,
    cancelled: bool,
    command: String,
    /// Character length of the executed command when `command` is only a shortened preview.
    #[serde(skip_serializing_if = "Option::is_none")]
    command_total_chars: Option<usize>,
    cwd: Option<String>,
    /// How the command environment was resolved, when it differs from what the
    /// workspace configuration would normally load (for example a blocked `.envrc`).
    #[serde(skip_serializing_if = "Option::is_none")]
    environment_notice: Option<String>,
    /// Bytes of normalized output the command produced.
    output_bytes: u64,
    /// Bytes of that output present in `output`.
    retained_output_bytes: u64,
    /// `output` is not the complete normalized output: it holds the beginning and the end,
    /// joined by a marker naming the omitted byte range (or only the end at tiny budgets).
    output_truncated: bool,
    /// Readable file holding the complete normalized output, when one was saved.
    #[serde(skip_serializing_if = "Option::is_none")]
    full_output_path: Option<String>,
    /// How to reach omitted output; present only when `output_truncated` is true.
    #[serde(skip_serializing_if = "Option::is_none")]
    output_notice: Option<String>,
    columns: u16,
    rows: u16,
    output: String,
}

/// Longest command echoed back to the model; the model already holds its own call.
const MAX_MODEL_COMMAND_ECHO_CHARS: usize = 240;

/// Inputs for the model-visible and full shell result encodings.
struct TerminalOutputEncoding<'a> {
    command: &'a str,
    cwd: Option<&'a Path>,
    status: &'a TerminalShellStatus,
    output: &'a LimitedOutput,
    /// Leading bytes of the normalized output, when `output` holds only its tail.
    output_head: Option<&'a str>,
    columns: u16,
    rows: u16,
    environment_notice: Option<&'a str>,
    /// Readable complete copy of the normalized output.
    full_output_path: Option<&'a Path>,
    /// Character budget the host keeps for one tool result in model context.
    model_context_chars: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LimitedOutput {
    text: String,
    original_bytes: usize,
    retained_bytes: usize,
    truncated: bool,
}

struct TerminalStreamOutput {
    raw: LimitedOutput,
    replay: LimitedOutput,
    clean: LimitedOutput,
    /// Leading bytes of the normalized output, bounded like the tail in `clean`.
    clean_head: String,
    /// Lines of the whole normalized output, also when `clean` holds only its tail.
    clean_lines: u64,
    raw_artifact_path: Option<PathBuf>,
    replay_artifact_path: Option<PathBuf>,
    clean_artifact_path: Option<PathBuf>,
    recording_path: Option<PathBuf>,
    recording_writer: Option<recording::AsyncShellRecordingWriter>,
    prelude_suppressed: bool,
}

/// Canonical verbatim (`\\?\`) prefixes are removed when representable: cmd.exe rejects
/// them as current directories and falls back to the Windows directory.
fn resolve_effective_cwd(
    arguments: &ShellRunArguments,
    session_cwd: Option<&Path>,
) -> Option<PathBuf> {
    let cwd = arguments.cwd.as_deref().map_or_else(
        || session_cwd.map(Path::to_path_buf),
        |cwd| {
            if cwd.is_absolute() {
                Some(cwd.to_path_buf())
            } else {
                session_cwd
                    .map(|base| base.join(cwd))
                    .or_else(|| Some(cwd.to_path_buf()))
            }
        },
    );
    cwd.map(|cwd| dunce::simplified(&cwd).to_path_buf())
}

/// The shell configuration that the host delivered, or else the one that applies in `cwd`.
fn effective_shell_config(
    delivered: &bcode_plugin_sdk::PluginConfigContext,
    cwd: Option<&Path>,
) -> Result<ShellToolConfig, String> {
    if let Some(value) = delivered.config.get("shell") {
        return serde_json::from_value(value.clone())
            .map_err(|_| "invalid host-delivered shell configuration".to_owned());
    }
    shell_config_with_environment(cwd, &bcode_config::ProcessConfigEnvironment)
        .map(|(config, _)| config)
}

/// Shell configuration plus the host's per-tool-result model context budget (characters).
fn shell_config_with_environment(
    cwd: Option<&Path>,
    environment: &impl bcode_config::ConfigEnvironment,
) -> Result<(ShellToolConfig, usize), String> {
    let paths = cwd.map_or_else(
        || bcode_config::default_config_paths_with_environment(environment),
        |cwd| default_config_paths_from_with_environment(cwd, environment),
    );
    load_config_from_paths_with_environment(&paths, environment)
        .map(|config| (config.tools.shell, config.model.tool_output.context_chars))
        .map_err(|error| error.to_string())
}

fn direnv_file_for(cwd: &Path) -> Option<PathBuf> {
    let mut current = cwd.to_path_buf();
    loop {
        let envrc = current.join(".envrc");
        if envrc.exists() {
            return Some(envrc);
        }
        if !current.pop() {
            return None;
        }
    }
}

#[path = "native/direnv_load.rs"]
mod direnv_load;
#[path = "native/direnv_probe.rs"]
mod direnv_probe;
#[path = "native/terminal_process.rs"]
mod terminal_process;

/// How the shell command environment is resolved for one invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DirenvSelection {
    /// Load the environment via `direnv` before starting the command.
    Use,
    /// Run with the inherited daemon environment; the notice explains a skipped `.envrc`.
    Inherit(Option<String>),
}

fn select_direnv_for_shell(
    cwd: Option<&Path>,
    config: ShellToolEnvConfig,
    direnv_program: &std::ffi::OsStr,
) -> Result<DirenvSelection, String> {
    select_direnv(
        cwd,
        config,
        |requested_cwd| direnv_probe::check_with(direnv_program, requested_cwd),
        |cwd| direnv_probe::rc_approval_with(direnv_program, cwd),
    )
}

fn select_direnv(
    cwd: Option<&Path>,
    config: ShellToolEnvConfig,
    probe: impl FnOnce(Option<&Path>) -> Result<(), String>,
    approval: impl FnOnce(&Path) -> direnv_probe::RcApproval,
) -> Result<DirenvSelection, String> {
    match config.mode {
        ShellToolEnvMode::Inherit => Ok(DirenvSelection::Inherit(None)),
        ShellToolEnvMode::Direnv => probe(cwd)
            .map(|()| DirenvSelection::Use)
            .map_err(|error| format!("shell env mode is direnv: {error}")),
        ShellToolEnvMode::Auto => {
            let Some(cwd) = cwd else {
                return Ok(DirenvSelection::Inherit(None));
            };
            let Some(envrc) = direnv_file_for(cwd) else {
                return Ok(DirenvSelection::Inherit(None));
            };
            let inherit = config.auto_fallback == ShellToolEnvAutoFallback::Inherit;
            match probe(Some(cwd)) {
                Ok(()) => {}
                Err(_) if inherit => {
                    return Ok(DirenvSelection::Inherit(Some(format!(
                        "direnv skipped: found {} but direnv is unavailable; ran with the inherited environment",
                        display(&envrc, cwd)
                    ))));
                }
                Err(error) => {
                    return Err(format!(
                        "found {}; {error}; repair the reported probe failure or explicitly set `[tools.shell.env] auto_fallback = \"inherit\"`",
                        display(&envrc, cwd)
                    ));
                }
            }
            // A blocked file would make `direnv exec` abort before the command runs.
            // Never approve it on the user's behalf: skip it and say so.
            let (path, state) = match approval(cwd) {
                direnv_probe::RcApproval::AllowedOrUnknown => return Ok(DirenvSelection::Use),
                direnv_probe::RcApproval::NotAllowed(path) => (path, "blocked (not allowed)"),
                direnv_probe::RcApproval::Denied(path) => (path, "denied"),
            };
            let path = display(&path, cwd);
            if inherit {
                Ok(DirenvSelection::Inherit(Some(format!(
                    "direnv skipped: {path} is {state}; ran with the inherited environment without loading it (approve it yourself with `direnv allow` to load it)"
                ))))
            } else {
                Err(format!(
                    "found {path}, but it is {state} by direnv; approve it yourself with `direnv allow` or explicitly set `[tools.shell.env] auto_fallback = \"inherit\"`"
                ))
            }
        }
    }
}

enum ShellEnvironmentPlan {
    Inherit { environment_notice: Option<String> },
    LoadDirenv(crate::job_supervisor::DirenvJobLoad),
}

fn plan_shell_environment(
    cwd: Option<&Path>,
    config: ShellToolEnvConfig,
    call_env_mode: Option<ShellRunEnvMode>,
    direnv_program: &std::ffi::OsStr,
) -> Result<ShellEnvironmentPlan, String> {
    if let Some(cwd) = cwd
        && !cwd.is_dir()
    {
        return Err(format!(
            "working directory {} does not exist or is not a directory",
            cwd.display()
        ));
    }
    let mut effective_config = config;
    if call_env_mode == Some(ShellRunEnvMode::Inherit) {
        effective_config.mode = ShellToolEnvMode::Inherit;
    }
    match select_direnv_for_shell(cwd, effective_config, direnv_program)? {
        DirenvSelection::Inherit(notice) => {
            let environment_notice = notice.or_else(|| {
                (call_env_mode == Some(ShellRunEnvMode::Inherit)).then(|| {
                    if let Some(cwd) = cwd
                        && let Some(envrc) = direnv_file_for(cwd)
                    {
                        format!(
                            "direnv skipped: env_mode = \"inherit\" requested for this call; ran with the inherited environment without loading {}",
                            display(&envrc, cwd)
                        )
                    } else {
                        "env_mode = \"inherit\" requested for this call; ran with the inherited environment".to_owned()
                    }
                })
            });
            Ok(ShellEnvironmentPlan::Inherit { environment_notice })
        }
        DirenvSelection::Use => {
            let cwd =
                cwd.ok_or_else(|| "direnv shell mode requires a working directory".to_owned())?;
            let envrc = direnv_file_for(cwd);
            let lock_target = envrc.as_deref().unwrap_or(cwd);
            let lock_key =
                std::fs::canonicalize(lock_target).unwrap_or_else(|_| lock_target.to_path_buf());
            let target_display = envrc.as_deref().map_or_else(
                || display(cwd, cwd).to_string(),
                |path| display(path, cwd).to_string(),
            );
            Ok(ShellEnvironmentPlan::LoadDirenv(
                crate::job_supervisor::DirenvJobLoad {
                    program: direnv_program.to_string_lossy().into_owned(),
                    cwd: cwd.to_path_buf(),
                    lock_id: direnv_load::lock_id_for(&lock_key),
                    lock_dir: Some(crate::job_supervisor::direnv::default_lock_dir()),
                    target_display,
                    timeout_ms: effective_config.load_timeout_ms.max(1),
                },
            ))
        }
    }
}

struct ResolvedShellEnvironment {
    remove_env: Vec<std::ffi::OsString>,
    set_env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    /// Model-visible explanation of how the environment was resolved, when notable.
    environment_notice: Option<String>,
}

#[allow(clippy::too_many_arguments)]
fn resolve_shell_environment(
    cwd: Option<&Path>,
    config: ShellToolEnvConfig,
    call_env_mode: Option<ShellRunEnvMode>,
    private_env: &[String],
    runtime_env: &[(&'static str, std::ffi::OsString)],
    direnv_program: &std::ffi::OsStr,
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
    clock: &crate::wait_clock::WaitClock,
    on_loading: impl FnOnce(),
) -> Result<ResolvedShellEnvironment, String> {
    let mut remove_env: Vec<std::ffi::OsString> =
        private_env.iter().map(std::ffi::OsString::from).collect();
    let mut set_env: Vec<(std::ffi::OsString, std::ffi::OsString)> = runtime_env
        .iter()
        .map(|(key, value)| (std::ffi::OsString::from(*key), value.clone()))
        .collect();
    match plan_shell_environment(cwd, config, call_env_mode, direnv_program)? {
        ShellEnvironmentPlan::Inherit { environment_notice } => Ok(ResolvedShellEnvironment {
            remove_env,
            set_env,
            environment_notice,
        }),
        ShellEnvironmentPlan::LoadDirenv(job_load) => {
            let envrc = direnv_file_for(&job_load.cwd);
            let lock_target = envrc.as_deref().unwrap_or(&job_load.cwd);
            let lock_key =
                std::fs::canonicalize(lock_target).unwrap_or_else(|_| lock_target.to_path_buf());
            on_loading();
            let loaded = direnv_load::load(&direnv_load::LoadRequest {
                program: direnv_program,
                cwd: &job_load.cwd,
                lock_key,
                remove_env: &remove_env,
                set_env: &set_env,
                timeout: Duration::from_millis(job_load.timeout_ms),
                cancellation,
                clock,
            })
            .map_err(|error| error.describe(&job_load.target_display))?;
            if !loaded.remove_env.is_empty() {
                set_env.retain(|(key, _)| !loaded.remove_env.contains(key));
                remove_env.extend(loaded.remove_env);
            }
            set_env.extend(loaded.set_env);
            Ok(ResolvedShellEnvironment {
                remove_env,
                set_env,
                environment_notice: None,
            })
        }
    }
}

fn shell_presentation_options(
    arguments: &ShellRunArguments,
    output_config: &ShellToolOutputConfig,
    arguments_json: &mut serde_json::Value,
) -> Result<(bool, bcode_config::ShellOutputPresentationPolicy), String> {
    let format_commands = arguments
        .format_commands
        .unwrap_or(output_config.format_commands);
    let policy = output_config.resolve_presentation_policy(Some(format_commands));
    if let Some(arguments) = arguments_json.as_object_mut() {
        arguments.insert("format_commands".to_owned(), json!(format_commands));
        arguments.insert(
            "presentation_policy".to_owned(),
            serde_json::to_value(&policy).map_err(|error| error.to_string())?,
        );
    }
    Ok((format_commands, policy))
}

#[derive(Debug, Clone)]
struct TerminalRunPaths<'a> {
    session_cwd: Option<&'a Path>,
    artifact_dir: Option<&'a Path>,
    bcode_runtime: Option<&'a bcode_tool::ToolBcodeRuntimeContext>,
    inputs: Option<&'a StdMutex<Inputs>>,
    primary_presentation: Option<Arc<StdMutex<PrimaryPresentationPublisher>>>,
}

#[cfg(all(test, unix))]
fn run_terminal_shell_command(
    events: ToolEventSink,
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
    progress_limits: bcode_plugin_sdk::TransientProgressLimits,
    tool_call_id: &str,
    arguments: &ShellRunArguments,
    arguments_json: serde_json::Value,
    paths: TerminalRunPaths<'_>,
) -> ToolInvocationResponse {
    run_terminal_shell_command_with_environment(
        events,
        cancellation,
        progress_limits,
        tool_call_id,
        arguments,
        arguments_json,
        paths,
        &bcode_config::ProcessConfigEnvironment,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_terminal_shell_command_with_config(
    events: ToolEventSink,
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
    progress_limits: bcode_plugin_sdk::TransientProgressLimits,
    tool_call_id: &str,
    arguments: &ShellRunArguments,
    arguments_json: serde_json::Value,
    paths: TerminalRunPaths<'_>,
    config: Option<&ShellToolConfig>,
) -> ToolInvocationResponse {
    let result = run_terminal_shell_command_inner(
        events,
        cancellation,
        progress_limits,
        tool_call_id,
        arguments,
        arguments_json,
        paths,
        &bcode_config::ProcessConfigEnvironment,
        config,
        &crate::wait_clock::WaitClock::default(),
        std::ffi::OsStr::new("direnv"),
    );
    result.unwrap_or_else(|error| ToolInvocationResponse {
        output: error,
        is_error: true,
        content: Vec::new(),
        full_output: None,
        result: None,
    })
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)] // Testable environment boundary keeps execution inputs explicit.
fn run_terminal_shell_command_with_environment(
    events: ToolEventSink,
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
    progress_limits: bcode_plugin_sdk::TransientProgressLimits,
    tool_call_id: &str,
    arguments: &ShellRunArguments,
    arguments_json: serde_json::Value,
    paths: TerminalRunPaths<'_>,
    environment: &impl bcode_config::ConfigEnvironment,
) -> ToolInvocationResponse {
    run_terminal_shell_command_with_clock(
        events,
        cancellation,
        progress_limits,
        tool_call_id,
        arguments,
        arguments_json,
        paths,
        environment,
        &crate::wait_clock::WaitClock::default(),
    )
}

/// [`run_terminal_shell_command_with_environment`] with its deadline judged by `clock`.
#[cfg(test)]
#[allow(clippy::too_many_arguments)] // Testable environment boundary keeps execution inputs explicit.
fn run_terminal_shell_command_with_clock(
    events: ToolEventSink,
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
    progress_limits: bcode_plugin_sdk::TransientProgressLimits,
    tool_call_id: &str,
    arguments: &ShellRunArguments,
    arguments_json: serde_json::Value,
    paths: TerminalRunPaths<'_>,
    environment: &impl bcode_config::ConfigEnvironment,
    clock: &crate::wait_clock::WaitClock,
) -> ToolInvocationResponse {
    match run_terminal_shell_command_inner(
        events,
        cancellation,
        progress_limits,
        tool_call_id,
        arguments,
        arguments_json,
        paths,
        environment,
        None,
        clock,
        std::ffi::OsStr::new("direnv"),
    ) {
        Ok(response) => response,
        Err(error) => ToolInvocationResponse {
            output: error,
            is_error: true,
            content: Vec::new(),
            full_output: None,
            result: None,
        },
    }
}

#[derive(Debug, Clone, Copy)]
struct ShellAppliedResize {
    columns: u16,
    rows: u16,
}

struct ShellInvocationActionReader<'a> {
    inputs: &'a StdMutex<Inputs>,
    started: Instant,
    recording: Option<recording::AsyncShellRecordingResizeSender>,
    applied_resizes: Arc<StdMutex<Vec<ShellAppliedResize>>>,
}

impl ShellInvocationActionReader<'_> {
    fn poll(&self, terminal: &dyn terminal_process::TerminalChild) -> Result<(), String> {
        // Bound each input batch so a resize flood cannot starve timeout/cancellation checks.
        for _ in 0..32 {
            let next = self
                .inputs
                .lock()
                .map_err(|_| "shell input state poisoned".to_owned())?
                .try_recv();
            let Ok(input) = next else {
                break;
            };
            let input = input?;
            if input.producer_id != "bcode.shell"
                || input.schema != SHELL_INVOCATION_INPUT_SCHEMA
                || input.schema_version != 1
            {
                return Err("unsupported shell invocation input schema".to_owned());
            }
            let event = serde_json::from_value::<ShellInvocationAction>(input.payload)
                .map_err(|error| format!("invalid shell invocation input: {error}"))?;
            match event {
                ShellInvocationAction::Resize { columns, rows } => {
                    if columns == 0 || rows == 0 {
                        return Err("terminal resize dimensions must be positive".to_owned());
                    }
                    let current = terminal.size().map_err(|error| error.to_string())?;
                    if current == (columns, rows) {
                        continue;
                    }
                    if let Some(recording) = &self.recording {
                        recording
                            .write_resize_with(
                                u64::try_from(self.started.elapsed().as_micros())
                                    .unwrap_or(u64::MAX),
                                columns,
                                rows,
                                || terminal.resize(columns, rows),
                            )
                            .map_err(|error| error.to_string())?;
                    } else {
                        terminal
                            .resize(columns, rows)
                            .map_err(|error| error.to_string())?;
                    }
                    let mut applied = self
                        .applied_resizes
                        .lock()
                        .map_err(|_| "shell applied resize state poisoned".to_owned())?;
                    applied.clear();
                    applied.push(ShellAppliedResize { columns, rows });
                }
                ShellInvocationAction::Input { text } => {
                    if text.len() > crate::contracts::MAX_SHELL_INPUT_BYTES {
                        return Err("typed shell input is too large".to_owned());
                    }
                    // A command that already ended, or a platform without typing support,
                    // drops the input rather than failing the invocation.
                    let _ = terminal.write_input(text.as_bytes());
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct TerminalShellStatus {
    exit_code: i32,
    signal: Option<String>,
    success: bool,
    timed_out: bool,
    cancelled: bool,
}

fn terminate_terminal_process(child: &mut dyn terminal_process::TerminalChild) -> io::Result<()> {
    child.terminate()
}

fn reap_terminal_child(
    child: &mut dyn terminal_process::TerminalChild,
) -> Result<terminal_process::TerminalExit, String> {
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        if let Some(status) = child.try_wait().map_err(|error| error.to_string())? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            return Err("terminal process did not exit during bounded cleanup".to_owned());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

type ShellCaptureObserver = Arc<
    dyn Fn(
            recording::ShellRecordingCommit,
            Option<crate::shell_output::ShellSemanticOutput>,
        ) -> bool
        + Send
        + Sync,
>;

struct TerminalCaptureUpdates {
    semantic: Arc<StdMutex<Option<crate::shell_output::ShellSemanticOutput>>>,
    presentation: Option<Arc<StdMutex<PrimaryPresentationPublisher>>>,
    latest: Arc<StdMutex<Option<recording::ShellRecordingCommit>>>,
    recording: std::cell::RefCell<Option<recording::ShellRecordingCommit>>,
    recording_pending: std::cell::Cell<bool>,
    observer: ShellCaptureObserver,
}

impl TerminalCaptureUpdates {
    fn publish(&self) {
        // Only the invocation thread calls the host; detached I/O workers never retain
        // callbacks into an invocation that may already have returned.
        let commit = self
            .latest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let semantic = self
            .semantic
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(commit) = &commit {
            *self.recording.borrow_mut() = Some(commit.clone());
        }
        // Once recording starts, semantic-only changes refresh that same artifact-bearing
        // primary. Separate replacements can otherwise erase the recording during IPC coalescing.
        // Keep a cadence-deferred latest value pending even when a quiet command produces
        // no further output. The invocation's polling loop retries without blocking capture.
        if commit.is_some() || semantic.is_some() {
            self.recording_pending.set(true);
        }
        let commit = commit.or_else(|| {
            self.recording_pending
                .get()
                .then(|| self.recording.borrow().clone())
                .flatten()
        });
        if let Some(commit) = commit {
            self.recording_pending
                .set(!(self.observer)(commit, semantic));
        } else if let Some(semantic) = semantic
            && let Some(presentation) = &self.presentation
        {
            let _ = on_this_thread(
                presentation
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .replace_as("bcode.shell.output", 1, &semantic),
            );
        }
    }
}

#[allow(clippy::too_many_arguments)] // The clock joins the explicit wait inputs; none group naturally.
fn wait_for_terminal_shell_status(
    child: &mut dyn terminal_process::TerminalChild,
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
    timeout: Duration,
    clock: &crate::wait_clock::WaitClock,
    tool_call_id: &str,
    next_sequence: u64,
    events: &ToolEventSink,
    control: Option<&ShellInvocationActionReader<'_>>,
    updates: Option<&TerminalCaptureUpdates>,
) -> Result<TerminalShellStatus, String> {
    let started = clock.now();
    let mut timed_out = false;
    let mut cancelled = false;
    let status = loop {
        if let Some(updates) = updates {
            updates.publish();
        }
        if let Some(control) = control {
            control.poll(&*child)?;
        }
        if let Some(status) = child.try_wait().map_err(|error| error.to_string())? {
            break status;
        }
        if cancellation.is_cancelled() {
            cancelled = true;
            emit_tool_lifecycle(
                events,
                ToolInvocationLifecycleEvent {
                    invocation_id: tool_call_id.to_owned(),
                    sequence: next_sequence,
                    stage: ToolInvocationLifecycleStage::Progress,
                    message: Some("cancellation requested; killing terminal process".to_owned()),
                    metadata: serde_json::Value::Null,
                },
            );
            terminate_terminal_process(child).map_err(|error| error.to_string())?;
            break reap_terminal_child(child)?;
        }
        if clock.now().saturating_duration_since(started) >= timeout {
            timed_out = true;
            emit_tool_lifecycle(
                events,
                ToolInvocationLifecycleEvent {
                    invocation_id: tool_call_id.to_owned(),
                    sequence: next_sequence,
                    stage: ToolInvocationLifecycleStage::Progress,
                    message: Some("timeout reached; killing terminal process".to_owned()),
                    metadata: serde_json::Value::Null,
                },
            );
            terminate_terminal_process(child).map_err(|error| error.to_string())?;
            break reap_terminal_child(child)?;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    Ok(TerminalShellStatus {
        exit_code: i32::try_from(status.code).unwrap_or(i32::MAX),
        success: status.success(),
        signal: status.signal,
        timed_out,
        cancelled,
    })
}

impl TerminalOutputEncoding<'_> {
    fn result(
        &self,
        command: (String, Option<usize>),
        output: &ModelOutputView,
    ) -> TerminalCommandOutput {
        let omitted = output.omitted();
        let output_truncated = !omitted.is_empty();
        let full_output_path = self.full_output_path.map(|path| path.display().to_string());
        let output_notice = output_truncated.then(|| {
            let shown = if output.head_bytes == 0 {
                format!(
                    "output shows only the last {} of {} bytes",
                    output.tail_bytes, output.original_bytes
                )
            } else {
                format!(
                    "output shows the first {} and last {} of {} bytes; bytes {}-{} omitted at the marker",
                    output.head_bytes,
                    output.tail_bytes,
                    output.original_bytes,
                    omitted.start,
                    omitted.end
                )
            };
            if full_output_path.is_some() {
                format!(
                    "{shown}; read them with artifact.read on full_output_path (offset_bytes={}, max_bytes={}) or artifact.grep; do not rerun the command",
                    omitted.start,
                    omitted.len()
                )
            } else {
                format!("{shown}; no complete copy was saved")
            }
        });
        TerminalCommandOutput {
            mode: "terminal",
            exit_code: Some(self.status.exit_code),
            timed_out: self.status.timed_out,
            cancelled: self.status.cancelled,
            command: command.0,
            command_total_chars: command.1,
            cwd: self.cwd.map(|cwd| cwd.display().to_string()),
            environment_notice: self.environment_notice.map(str::to_owned),
            output_bytes: u64::try_from(output.original_bytes).unwrap_or(u64::MAX),
            retained_output_bytes: u64::try_from(output.head_bytes + output.tail_bytes)
                .unwrap_or(u64::MAX),
            output_truncated,
            full_output_path,
            output_notice,
            columns: self.columns,
            rows: self.rows,
            output: output.text.clone(),
        }
    }

    /// Retained normalized output: its leading bytes and its trailing bytes, which are
    /// contiguous when the whole output was retained.
    fn retained_source(&self) -> RetainedOutput<'_> {
        let total = self.output.original_bytes.max(self.output.text.len());
        let tail = self.output.text.as_str();
        let tail_offset = total - tail.len();
        if tail_offset == 0 {
            return RetainedOutput {
                head: tail,
                tail,
                tail_offset: 0,
                total,
            };
        }
        let head = self.output_head.unwrap_or_default();
        let head = &head[..head.floor_char_boundary(head.len().min(tail_offset))];
        RetainedOutput {
            head,
            tail,
            tail_offset,
            total,
        }
    }
}

/// Leading and trailing retained bytes of one normalized shell output.
struct RetainedOutput<'a> {
    /// Bytes `0..head.len()` of the output; the whole output when it is complete.
    head: &'a str,
    /// Bytes `tail_offset..total` of the output; the whole output when it is complete.
    tail: &'a str,
    tail_offset: usize,
    total: usize,
}

/// Model-visible selection of shell output: a head and a tail of the normalized output,
/// joined by an omission marker naming the omitted byte range when they are not contiguous.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ModelOutputView {
    text: String,
    original_bytes: usize,
    head_bytes: usize,
    tail_bytes: usize,
}

impl ModelOutputView {
    /// Byte range of the normalized output absent from `text`.
    const fn omitted(&self) -> std::ops::Range<usize> {
        let end = self.original_bytes.saturating_sub(self.tail_bytes);
        if self.head_bytes >= end {
            end..end
        } else {
            self.head_bytes..end
        }
    }
}

impl RetainedOutput<'_> {
    /// The whole output is retained (`head` and `tail` both hold it).
    const fn is_complete(&self) -> bool {
        self.tail_offset == 0
    }

    const fn available(&self) -> usize {
        if self.is_complete() {
            self.tail.len()
        } else {
            self.head.len() + self.tail.len()
        }
    }

    /// Select at most `visible_bytes` of output, split between head and tail, with an
    /// omission marker between them when bytes are left out.
    fn select(&self, visible_bytes: usize, full_output_path: Option<&Path>) -> ModelOutputView {
        if self.is_complete() && visible_bytes >= self.total {
            return ModelOutputView {
                text: self.tail.to_owned(),
                original_bytes: self.total,
                head_bytes: self.total,
                tail_bytes: 0,
            };
        }
        let tail_available = self.tail.len();
        let head_available = self.head.len();
        let mut head_want = visible_bytes / 2;
        let mut tail_want = visible_bytes - head_want;
        if head_want > head_available {
            tail_want = tail_want.saturating_add(head_want - head_available);
            head_want = head_available;
        }
        if tail_want > tail_available {
            head_want = head_want
                .saturating_add(tail_want - tail_available)
                .min(head_available);
            tail_want = tail_available;
        }
        let mut head_end = self.head.floor_char_boundary(head_want);
        let mut tail_start = utf8_boundary_at_or_after(self.tail, tail_available - tail_want);
        if head_end < self.tail_offset + tail_start {
            // Prefer whole lines at each cut when a line boundary is near it.
            if let Some(newline) = self.head[..head_end].rfind('\n')
                && newline + 1 >= head_end - head_end / 4
            {
                head_end = newline + 1;
            }
            let kept_tail = tail_available - tail_start;
            if let Some(newline) = self.tail[tail_start..].find('\n')
                && newline < kept_tail / 4
                && newline + 1 < kept_tail
            {
                tail_start += newline + 1;
            }
        }
        let head = &self.head[..head_end];
        let tail = &self.tail[tail_start..];
        let omitted_start = head_end;
        let omitted_end = self.tail_offset + tail_start;
        let text = if omitted_start >= omitted_end {
            format!("{head}{tail}")
        } else {
            let separator = if head.is_empty() || head.ends_with('\n') {
                ""
            } else {
                "\n"
            };
            let recovery = if full_output_path.is_some() {
                "see output_notice"
            } else {
                "not saved"
            };
            format!(
                "{head}{separator}[... omitted output bytes {omitted_start}-{omitted_end} of {}; {recovery} ...]\n{tail}",
                self.total
            )
        };
        ModelOutputView {
            text,
            original_bytes: self.total,
            head_bytes: head_end,
            tail_bytes: tail.len(),
        }
    }
}

/// Encode the model-visible result within the host's per-result context budget, so that
/// its truncation indicators describe exactly the text the model receives, and the result kept
/// for traces, whose output is bounded only by [`MAX_INLINE_TERMINAL_OUTPUT_BYTES`]. The model
/// sees the beginning and the end of long output.
fn encode_terminal_output(
    input: &TerminalOutputEncoding<'_>,
) -> Result<(String, String, ModelOutputView), String> {
    let encode = |value: &TerminalCommandOutput| {
        serde_json::to_string(value).map_err(|error| error.to_string())
    };
    let command_preview = command_echo_preview(input.command);
    let source = input.retained_source();
    let encode_visible = |visible_bytes: usize| -> Result<(String, ModelOutputView), String> {
        let view = source.select(visible_bytes, input.full_output_path);
        let encoded = encode(&input.result(command_preview.clone(), &view))?;
        Ok((encoded, view))
    };
    let fits = |encoded: &str| encoded.chars().count() <= input.model_context_chars;
    let max_visible = source.available().min(MAX_INLINE_TERMINAL_OUTPUT_BYTES);
    let (mut encoded, mut visible) = encode_visible(max_visible)?;
    if !fits(&encoded) {
        // Largest visible byte count whose encoding fits; markers and escapes make the
        // encoded length differ from the byte count, so measure rather than estimate.
        let (mut low, mut high) = (0, max_visible);
        let mut best = None;
        while low < high {
            let middle = low + (high - low).div_ceil(2);
            let candidate = encode_visible(middle)?;
            if fits(&candidate.0) {
                low = middle;
                best = Some(candidate);
            } else {
                high = middle - 1;
            }
        }
        match best.map_or_else(|| encode_visible(0).map(Some), |best| Ok(Some(best)))? {
            Some((candidate, view)) if fits(&candidate) => {
                encoded = candidate;
                visible = view;
            }
            _ => {
                visible = ModelOutputView {
                    text: String::new(),
                    original_bytes: source.total,
                    head_bytes: 0,
                    tail_bytes: 0,
                };
                encoded = encode(&input.result(command_preview, &visible))?;
            }
        }
    }
    let full_view = source.select(max_visible, input.full_output_path);
    let full_encoded = encode(&input.result((input.command.to_owned(), None), &full_view))?;
    Ok((encoded, full_encoded, visible))
}

fn command_echo_preview(command: &str) -> (String, Option<usize>) {
    let mut chars = command.char_indices();
    match chars.nth(MAX_MODEL_COMMAND_ECHO_CHARS) {
        Some((end, _)) => (
            format!("{}…", &command[..end]),
            Some(command.chars().count()),
        ),
        None => (command.to_owned(), None),
    }
}

/// Variables shell commands never inherit: Bcode's own, those that chose the configuration of the
/// client which started this process, the hosting process's
/// ([`bcode_config::host_environment`]), and the configured `remove_env`.
fn private_shell_environment(configured: &[String]) -> Vec<String> {
    DAEMON_PRIVATE_ENV_VARS
        .iter()
        .chain(&bcode_config::SELECTION_VARIABLES)
        .map(|name| (*name).to_owned())
        .chain(bcode_config::host_environment::host_private_env())
        .chain(configured.iter().cloned())
        .collect()
}

/// Variables the command of a workflow step does not inherit: those of
/// [`private_shell_environment`] without the ones of Bcode's own that the step asks for. What the
/// hosting process or `remove_env` keeps private stays so, and asking for it is an error.
fn private_step_environment(
    configured: &[String],
    inherited: &[String],
) -> Result<Vec<String>, String> {
    let mut kept = bcode_config::host_environment::host_private_env();
    kept.extend(configured.iter().cloned());
    if let Some(name) = inherited.iter().find(|name| kept.contains(name)) {
        return Err(format!(
            "`inherit_env` names `{name}`, which `tools.shell.remove_env` or the application that \
             hosts Bcode keeps from every command"
        ));
    }
    let mut private = private_shell_environment(configured);
    private.retain(|name| !inherited.contains(name));
    Ok(private)
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn run_terminal_shell_command_inner(
    events: ToolEventSink,
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
    progress_limits: bcode_plugin_sdk::TransientProgressLimits,
    tool_call_id: &str,
    arguments: &ShellRunArguments,
    mut arguments_json: serde_json::Value,
    paths: TerminalRunPaths<'_>,
    environment: &impl bcode_config::ConfigEnvironment,
    explicit_config: Option<&ShellToolConfig>,
    clock: &crate::wait_clock::WaitClock,
    direnv_program: &std::ffi::OsStr,
) -> Result<ToolInvocationResponse, String> {
    let timeout = Duration::from_millis(arguments.timeout_ms.unwrap_or(DEFAULT_SHELL_TIMEOUT_MS));
    let cwd = resolve_effective_cwd(arguments, paths.session_cwd);
    let (shell_config, model_context_chars) = explicit_config.map_or_else(
        || shell_config_with_environment(cwd.as_deref(), environment),
        |config| {
            // A host-delivered shell configuration replaces only the shell section; the
            // model context budget remains the user's configured one.
            let model_context_chars = shell_config_with_environment(cwd.as_deref(), environment)
                .map_or_else(
                    |_| bcode_config::ToolOutputConfig::default().context_chars,
                    |(_, model_context_chars)| model_context_chars,
                );
            Ok((config.clone(), model_context_chars))
        },
    )?;
    let (format_commands, presentation_policy) =
        shell_presentation_options(arguments, &shell_config.output, &mut arguments_json)?;
    let columns = arguments.terminal_columns(DEFAULT_TERMINAL_COLUMNS);
    let rows = arguments.terminal_rows(DEFAULT_TERMINAL_ROWS);
    let private_env = private_shell_environment(&shell_config.remove_env);
    let runtime_env = paths
        .bcode_runtime
        .map_or_default(|runtime| bcode_runtime_environment(runtime, std::env::var_os("PATH")));
    let mut lifecycle_sequence = 1_u64;
    let resolved_env = resolve_shell_environment(
        cwd.as_deref(),
        shell_config.env,
        arguments.env_mode,
        &private_env,
        &runtime_env,
        direnv_program,
        cancellation,
        clock,
        || {
            emit_tool_lifecycle(
                &events,
                ToolInvocationLifecycleEvent {
                    invocation_id: tool_call_id.to_owned(),
                    sequence: lifecycle_sequence,
                    stage: ToolInvocationLifecycleStage::Progress,
                    message: Some("loading direnv environment".to_owned()),
                    metadata: serde_json::Value::Null,
                },
            );
            lifecycle_sequence += 1;
        },
    )?;
    let ResolvedShellEnvironment {
        remove_env,
        set_env,
        environment_notice,
    } = resolved_env;
    emit_tool_lifecycle(
        &events,
        ToolInvocationLifecycleEvent {
            invocation_id: tool_call_id.to_owned(),
            sequence: lifecycle_sequence,
            stage: ToolInvocationLifecycleStage::Progress,
            message: Some(format!("starting command: {}", arguments.command)),
            metadata: serde_json::Value::Null,
        },
    );
    lifecycle_sequence += 1;
    // The command's time limit starts only after direnv finished loading.
    // The recording's timeline is real time; only the deadline is judged by `clock`.
    let started = Instant::now();
    let budget = ShellExecutionBudget {
        deadline: clock.now() + timeout,
        cancellation: cancellation.clone(),
        clock: clock.clone(),
    };
    let program = shell_program();
    let args = shell_args(&arguments.command);
    let prelude_markers = prelude_markers_from_output_config(&shell_config.output);
    let capture_cancellation = bcode_plugin_sdk::ServiceCancellation::default();
    let capture_guard = CaptureCancellationGuard(capture_cancellation.clone());
    let reader_budget = ShellExecutionBudget {
        deadline: budget.deadline + Duration::from_millis(500),
        cancellation: capture_cancellation,
        clock: clock.clone(),
    };
    let (mut child, mut reader) = terminal_process::spawn(
        &terminal_process::TerminalSpawn {
            program,
            args: &args,
            cwd: cwd.as_deref(),
            remove_env: &remove_env,
            set_env: &set_env,
            columns,
            rows,
        },
        reader_budget.clone(),
    )?;
    let clean_artifact_path = clean_artifact_path(paths.artifact_dir, tool_call_id)?;
    let raw_artifact_path = raw_artifact_path(paths.artifact_dir, tool_call_id)?;
    let replay_artifact_path = replay_artifact_path(paths.artifact_dir, tool_call_id)?;
    let recording_path = recording_artifact_path(paths.artifact_dir, tool_call_id)?;
    let latest_commit = Arc::new(StdMutex::new(None));
    let semantic = Arc::new(StdMutex::new(None));
    let semantic_presentation = paths.primary_presentation.clone().unwrap_or_else(|| {
        Arc::new(StdMutex::new(
            PrimaryPresentationPublisher::with_limits_and_cancellation(
                events.clone(),
                tool_call_id,
                "bcode.shell",
                "bcode.shell.output",
                1,
                bcode_tool::ToolPresentationRetention::RetainLatest,
                progress_limits,
                cancellation.clone(),
            ),
        ))
    });
    let updates = TerminalCaptureUpdates {
        recording: std::cell::RefCell::new(None),
        recording_pending: std::cell::Cell::new(false),
        semantic: Arc::clone(&semantic),
        presentation: Some(Arc::clone(&semantic_presentation)),
        latest: Arc::clone(&latest_commit),
        observer: shell_capture_observer(
            Some(semantic_presentation),
            &events,
            tool_call_id,
            arguments.timeout_ms.unwrap_or(DEFAULT_SHELL_TIMEOUT_MS),
            arguments_json.clone(),
            progress_limits,
            cancellation.clone(),
        ),
    };
    let (recording_ready_tx, recording_ready_rx) = std::sync::mpsc::channel();
    let (stream_tx, stream_rx) = std::sync::mpsc::channel();
    let cancellation_for_reader = cancellation.clone();
    let wait_events = events.clone();
    let reader_thread = std::thread::spawn({
        let tool_call_id = tool_call_id.to_owned();
        move || {
            let result = read_limited_streaming(
                &mut reader,
                &events,
                &tool_call_id,
                &ShellVisualStreamContext {
                    columns,
                    rows,
                    timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                    arguments: arguments_json,
                    primary_presentation: paths.primary_presentation,
                    prelude_markers,
                    progress_limits,
                    cancellation: cancellation_for_reader,
                },
                TerminalStreamPaths {
                    semantic: Some(semantic),
                    clean: clean_artifact_path,
                    raw: raw_artifact_path,
                    replay: replay_artifact_path,
                    recording: recording_path,
                    recording_ready: Some(recording_ready_tx),
                    budget: Some(reader_budget),
                    commits: Some(latest_commit),
                },
            );
            let _ = stream_tx.send(result);
        }
    });

    let initialization_budget = ShellExecutionBudget {
        deadline: if cancellation.is_cancelled() {
            clock.now() + Duration::from_millis(500)
        } else {
            budget.deadline + Duration::from_millis(500)
        },
        cancellation: if cancellation.is_cancelled() {
            // A pre-cancelled invocation still gets a short chance to record its terminal state.
            bcode_plugin_sdk::ServiceCancellation::default()
        } else {
            cancellation.clone()
        },
        clock: clock.clone(),
    };
    let recording =
        match initialization_budget.receive_with(&recording_ready_rx, || updates.publish()) {
            Ok(recording) => recording,
            Err(error) => {
                let _ = terminate_terminal_process(&mut *child);
                let _ = reap_terminal_child(&mut *child);
                return Err(error);
            }
        };
    let applied_resizes = Arc::new(StdMutex::new(Vec::new()));
    let control = paths.inputs.map(|inputs| ShellInvocationActionReader {
        inputs,
        started,
        recording,
        applied_resizes: Arc::clone(&applied_resizes),
    });
    let status = match wait_for_terminal_shell_status(
        &mut *child,
        cancellation,
        budget.deadline.saturating_duration_since(clock.now()),
        clock,
        tool_call_id,
        lifecycle_sequence,
        &wait_events,
        control.as_ref(),
        Some(&updates),
    ) {
        Ok(status) => status,
        Err(error) => {
            let _ = terminate_terminal_process(&mut *child);
            let _ = reap_terminal_child(&mut *child);
            return Err(error);
        }
    };
    // Releasing the terminal ends output on platforms where it is held until then.
    drop(child);
    let capture_budget = if status.timed_out || status.cancelled {
        // Bounded cleanup grace preserves terminal status and recordings after killing the child.
        ShellExecutionBudget {
            deadline: clock.now() + Duration::from_millis(500),
            cancellation: bcode_plugin_sdk::ServiceCancellation::default(),
            clock: clock.clone(),
        }
    } else {
        budget
    };
    let mut stream_output = capture_budget.receive_with(&stream_rx, || updates.publish())??;
    reader_thread
        .join()
        .map_err(|_| "output reader thread panicked".to_owned())?;
    let finalization_budget = ShellExecutionBudget {
        deadline: capture_budget.deadline,
        cancellation: capture_guard.0.clone(),
        clock: clock.clone(),
    };
    if let Some(writer) = &mut stream_output.recording_writer {
        writer.set_budget(finalization_budget);
    }
    let (finish_tx, finish_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = finalize_recording(&mut stream_output, started, &status, columns, rows)
            .map(|recording_ref| (stream_output, status, recording_ref));
        let _ = finish_tx.send(result);
    });
    let (stream_output, status, recording_ref) =
        capture_budget.receive_with(&finish_rx, || updates.publish())??;
    updates.publish();
    let (final_columns, final_rows) = applied_resizes
        .lock()
        .map_err(|_| "shell applied resize state poisoned".to_owned())?
        .last()
        .map_or((columns, rows), |resize| (resize.columns, resize.rows));
    terminal_shell_response(
        tool_call_id,
        TerminalShellResponseInput {
            arguments,
            cwd: cwd.as_deref(),
            status,
            started,
            stream_output: &stream_output,
            recording_ref,
            columns: final_columns,
            rows: final_rows,
            format_commands,
            presentation_policy,
            environment_notice: environment_notice.as_deref(),
            model_context_chars,
        },
    )
}

#[derive(Clone)]
struct TerminalShellResponseInput<'a> {
    arguments: &'a ShellRunArguments,
    cwd: Option<&'a Path>,
    status: TerminalShellStatus,
    started: Instant,
    stream_output: &'a TerminalStreamOutput,
    recording_ref: Option<ToolArtifactRef>,
    columns: u16,
    rows: u16,
    format_commands: bool,
    presentation_policy: bcode_config::ShellOutputPresentationPolicy,
    environment_notice: Option<&'a str>,
    /// Host character budget for this result in model context.
    model_context_chars: usize,
}

fn terminal_shell_response(
    tool_call_id: &str,
    input: TerminalShellResponseInput<'_>,
) -> Result<ToolInvocationResponse, String> {
    let (encoded, full_encoded, _model_visible_output) =
        encode_terminal_output(&TerminalOutputEncoding {
            command: &input.arguments.command,
            cwd: input.cwd,
            status: &input.status,
            output: &input.stream_output.clean,
            output_head: Some(&input.stream_output.clean_head),
            columns: input.columns,
            rows: input.rows,
            environment_notice: input.environment_notice,
            full_output_path: input.stream_output.clean_artifact_path.as_deref(),
            model_context_chars: input.model_context_chars,
        })?;
    let raw_inline_output = limit_terminal_inline_output(&input.stream_output.raw);
    let replay_inline_output = limit_terminal_inline_output(&input.stream_output.replay);
    let artifact_inline_output = if input.stream_output.prelude_suppressed {
        &replay_inline_output
    } else {
        &raw_inline_output
    };
    let replay_output = if input.stream_output.prelude_suppressed {
        &input.stream_output.replay
    } else {
        &input.stream_output.raw
    };
    let replay_path = if input.stream_output.prelude_suppressed {
        input.stream_output.replay_artifact_path.as_deref()
    } else {
        input.stream_output.raw_artifact_path.as_deref()
    };
    let replay_ref = input.recording_ref.or_else(|| {
        replay_path.map(|path| raw_artifact_ref(path, replay_output, input.columns, input.rows))
    });
    let mut semantic_ref = input
        .stream_output
        .clean_artifact_path
        .as_deref()
        .map_or_else(
            || ToolArtifactRef {
                key: "clean_output".into(),
                content_type: Some("text/plain; charset=utf-8".into()),
                storage_uri: None,
                byte_len: Some(input.stream_output.clean.original_bytes as u64),
                metadata: None,
            },
            |path| clean_artifact_ref(path, &input.stream_output.clean),
        );
    let metadata = semantic_ref.metadata.get_or_insert_with(|| json!({}));
    metadata["semantic_preview"] = json!({"version":1, "text":input.stream_output.clean.text,
        "bytes":input.stream_output.clean.original_bytes, "truncated":input.stream_output.clean.truncated,
        "command":input.arguments.command, "cwd":input.cwd});
    Ok(ToolInvocationResponse {
        output: encoded,
        is_error: input.status.timed_out || input.status.cancelled || !input.status.success,
        content: Vec::new(),
        full_output: Some(full_encoded),
        result: Some(shell_run_artifact(
            tool_call_id,
            &ShellRunResult::Terminal {
                exit_code: Some(input.status.exit_code),
                timed_out: input.status.timed_out,
                cancelled: input.status.cancelled,
                duration_ms: Some(
                    u64::try_from(input.started.elapsed().as_millis()).unwrap_or(u64::MAX),
                ),
                output_tail: artifact_inline_output.text.clone(),
                output_truncated: artifact_inline_output.truncated,
                output_bytes: Some(
                    u64::try_from(artifact_inline_output.original_bytes).unwrap_or(u64::MAX),
                ),
                retained_output_bytes: Some(
                    u64::try_from(artifact_inline_output.retained_bytes).unwrap_or(u64::MAX),
                ),
                columns: input.columns,
                rows: input.rows,
                format_commands: input.format_commands,
                presentation_policy: Some(input.presentation_policy),
            },
            input.stream_output.clean_lines,
            Some(semantic_ref),
            replay_ref,
        )),
    })
}

fn limit_terminal_inline_output(output: &LimitedOutput) -> LimitedOutput {
    let bytes = output.text.as_bytes();
    let limit = MAX_INLINE_TERMINAL_OUTPUT_BYTES.min(bytes.len());
    let start = bytes.len().saturating_sub(limit);
    let start = utf8_boundary_at_or_after(&output.text, start);
    let text = output.text[start..].to_owned();
    LimitedOutput {
        text,
        original_bytes: output.original_bytes,
        retained_bytes: bytes.len().saturating_sub(start),
        truncated: output.truncated || start > 0,
    }
}

const fn utf8_boundary_at_or_after(value: &str, mut index: usize) -> usize {
    while index < value.len() && !value.is_char_boundary(index) {
        index = index.saturating_add(1);
    }
    index
}

#[cfg(unix)]
const fn shell_program() -> &'static str {
    // Pipeline failures are part of the shell tool contract. /bin/sh may be dash,
    // which does not support pipefail; select the shell that implements it.
    "bash"
}

#[cfg(windows)]
const fn shell_program() -> &'static str {
    "cmd"
}

#[cfg(unix)]
fn shell_args(command: &str) -> Vec<String> {
    vec![
        "-o".to_string(),
        "pipefail".to_string(),
        "-c".to_string(),
        command.to_string(),
    ]
}

#[cfg(windows)]
fn shell_args(command: &str) -> Vec<String> {
    vec!["/C".to_string(), command.to_string()]
}

struct TerminalStreamPaths {
    semantic: Option<Arc<StdMutex<Option<crate::shell_output::ShellSemanticOutput>>>>,
    commits: Option<Arc<StdMutex<Option<recording::ShellRecordingCommit>>>>,
    budget: Option<ShellExecutionBudget>,
    clean: Option<PathBuf>,
    raw: Option<PathBuf>,
    replay: Option<PathBuf>,
    recording: Option<PathBuf>,
    recording_ready:
        Option<std::sync::mpsc::Sender<Option<recording::AsyncShellRecordingResizeSender>>>,
}

#[derive(Clone, Default)]
struct PreludeGateMarkers {
    live: Vec<String>,
    replay: Vec<String>,
    clean: Vec<String>,
}

#[derive(Clone)]
struct ShellVisualStreamContext {
    columns: u16,
    rows: u16,
    timeout_ms: u64,
    arguments: serde_json::Value,
    primary_presentation: Option<Arc<StdMutex<PrimaryPresentationPublisher>>>,
    prelude_markers: PreludeGateMarkers,
    progress_limits: bcode_plugin_sdk::TransientProgressLimits,
    cancellation: bcode_plugin_sdk::ServiceCancellation,
}

const PRELUDE_GATE_BUFFER_LIMIT: usize = 4 * 1024 * 1024;
const STREAM_READ_BUFFER_BYTES: usize = 16 * 1024;

/// One deadline covers process execution, capture, and artifact finalization.
#[derive(Clone)]
struct ShellExecutionBudget {
    deadline: Instant,
    cancellation: bcode_plugin_sdk::ServiceCancellation,
    /// The clock `deadline` is judged by.
    clock: crate::wait_clock::WaitClock,
}

struct CaptureCancellationGuard(bcode_plugin_sdk::ServiceCancellation);

impl Drop for CaptureCancellationGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl ShellExecutionBudget {
    fn stopped(&self) -> bool {
        self.cancellation.is_cancelled() || self.clock.now() >= self.deadline
    }

    fn check(&self) -> Result<(), String> {
        if self.cancellation.is_cancelled() {
            Err("shell invocation cancelled; output capture/finalization incomplete".to_owned())
        } else if self.clock.now() >= self.deadline {
            Err("shell invocation timed out; output capture/finalization incomplete".to_owned())
        } else {
            Ok(())
        }
    }

    #[cfg(test)]
    fn receive<T>(&self, receiver: &std::sync::mpsc::Receiver<T>) -> Result<T, String> {
        self.receive_with(receiver, || {})
    }

    fn receive_with<T>(
        &self,
        receiver: &std::sync::mpsc::Receiver<T>,
        publish: impl Fn(),
    ) -> Result<T, String> {
        loop {
            self.check()?;
            publish();
            match receiver.recv_timeout(Duration::from_millis(10)) {
                Ok(value) => return Ok(value),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("shell capture worker stopped before returning a result".to_owned());
                }
            }
        }
    }
}

struct PreludeGate {
    markers: Vec<Vec<u8>>,
    buffer: Vec<u8>,
    passed: bool,
    failed_open: bool,
}

impl PreludeGate {
    fn new(markers: Vec<String>) -> Self {
        let markers = markers
            .into_iter()
            .filter(|marker| !marker.is_empty())
            .map(String::into_bytes)
            .collect::<Vec<_>>();
        let passed = markers.is_empty();
        Self {
            markers,
            buffer: Vec::new(),
            passed,
            failed_open: false,
        }
    }

    fn write(&mut self, chunk: &[u8]) -> Vec<u8> {
        if self.markers.is_empty() {
            return chunk.to_vec();
        }
        if self.passed || self.failed_open {
            return chunk.to_vec();
        }
        self.buffer.extend_from_slice(chunk);
        if let Some((index, marker_len)) = find_first_marker(&self.buffer, &self.markers) {
            let mut start = index.saturating_add(marker_len);
            if self.buffer.get(start) == Some(&b'\r') {
                start = start.saturating_add(1);
            }
            if self.buffer.get(start) == Some(&b'\n') {
                start = start.saturating_add(1);
            }
            let output = self.buffer[start..].to_vec();
            self.buffer.clear();
            self.passed = true;
            return output;
        }
        if self.buffer.len() > PRELUDE_GATE_BUFFER_LIMIT {
            self.failed_open = true;
            return std::mem::take(&mut self.buffer);
        }
        Vec::new()
    }

    fn finish(&mut self) -> Vec<u8> {
        if self.passed || self.failed_open {
            Vec::new()
        } else {
            self.failed_open = true;
            std::mem::take(&mut self.buffer)
        }
    }

    const fn suppressed_prelude(&self) -> bool {
        !self.markers.is_empty() && self.passed && !self.failed_open
    }
}

fn find_first_marker(haystack: &[u8], markers: &[Vec<u8>]) -> Option<(usize, usize)> {
    markers
        .iter()
        .filter_map(|marker| find_bytes(haystack, marker).map(|index| (index, marker.len())))
        .min_by_key(|(index, _len)| *index)
}

fn prelude_markers_from_output_config(config: &ShellToolOutputConfig) -> PreludeGateMarkers {
    let mut markers = PreludeGateMarkers::default();
    for gate in config
        .prelude_gates
        .iter()
        .filter(|gate| gate.enabled && !gate.marker.is_empty())
    {
        if gate.hide_from.contains(&ShellToolPreludeGateTarget::Live) {
            markers.live.push(gate.marker.clone());
        }
        if gate.hide_from.contains(&ShellToolPreludeGateTarget::Replay) {
            markers.replay.push(gate.marker.clone());
        }
        if gate.hide_from.contains(&ShellToolPreludeGateTarget::Clean) {
            markers.clean.push(gate.marker.clone());
        }
    }
    markers
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

struct RetainedStream {
    bytes: Vec<u8>,
    original_bytes: usize,
    truncated: bool,
}

impl RetainedStream {
    const fn new() -> Self {
        Self {
            bytes: Vec::new(),
            original_bytes: 0,
            truncated: false,
        }
    }

    fn write_chunk(
        &mut self,
        writer: &mut dyn Write,
        chunk: &[u8],
        max_bytes: usize,
    ) -> Result<(), String> {
        self.original_bytes = self.original_bytes.saturating_add(chunk.len());
        let remaining = max_bytes.saturating_sub(self.bytes.len());
        if remaining == 0 {
            self.truncated = true;
            return Ok(());
        }
        let retained = chunk.len().min(remaining);
        writer
            .write_all(&chunk[..retained])
            .map_err(|error| error.to_string())?;
        self.bytes.extend_from_slice(&chunk[..retained]);
        self.truncated = self.truncated || retained < chunk.len();
        Ok(())
    }

    fn limited_output(&self, max_bytes: usize) -> LimitedOutput {
        limit_output_bytes_with_original(
            &self.bytes,
            self.original_bytes,
            max_bytes,
            self.truncated,
        )
    }
}

#[allow(clippy::too_many_lines)]
fn read_limited_streaming<R>(
    mut reader: R,
    events: &ToolEventSink,
    tool_call_id: &str,
    visual_context: &ShellVisualStreamContext,
    paths: TerminalStreamPaths,
) -> Result<TerminalStreamOutput, String>
where
    R: Read,
{
    let capture_budget = paths
        .budget
        .clone()
        .unwrap_or_else(|| ShellExecutionBudget {
            deadline: Instant::now()
                + Duration::from_millis(visual_context.timeout_ms)
                + Duration::from_millis(500),
            cancellation: visual_context.cancellation.clone(),
            clock: crate::wait_clock::WaitClock::default(),
        });
    let mut raw = RetainedStream::new();
    let mut replay = RetainedStream::new();
    let mut raw_writer = raw_artifact_writer(paths.raw.as_deref())?;
    let mut replay_writer = raw_artifact_writer(paths.replay.as_deref())?;
    let mut clean_writer = clean_artifact_writer(paths.clean.as_deref())?;
    let observer_budget = capture_budget.clone();
    let commit_sender = paths.commits.clone();
    let mut recording_writer = paths
        .recording
        .as_deref()
        .map(|path| {
            recording::AsyncShellRecordingWriter::create_with_observer(
                path,
                visual_context.columns,
                visual_context.rows,
                Some(Arc::new({
                    let observer = shell_recording_commit_observer(
                        visual_context.primary_presentation.clone(),
                        events,
                        tool_call_id,
                        visual_context.timeout_ms,
                        visual_context.arguments.clone(),
                        visual_context.progress_limits,
                        visual_context.cancellation.clone(),
                    );
                    move |commit| {
                        if !observer_budget.stopped() {
                            if let Some(sender) = &commit_sender {
                                *sender
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                    Some(commit);
                            } else {
                                observer(commit);
                            }
                        }
                    }
                })),
            )
        })
        .transpose()
        .map_err(|error| error.to_string())?;
    if let Some(writer) = &mut recording_writer {
        writer.set_budget(capture_budget.clone());
    }
    let recording_resize_sender = recording_writer
        .as_ref()
        .map(recording::AsyncShellRecordingWriter::resize_sender);
    if let Some(ready) = paths.recording_ready.as_ref() {
        let _ = ready.send(recording_resize_sender);
    }
    let mut cleaner = terminal_clean::TerminalCleanWriter::new(
        &mut clean_writer,
        visual_context.columns,
        visual_context.rows,
        MAX_INLINE_TERMINAL_OUTPUT_BYTES,
    );
    let mut buffer = [0_u8; STREAM_READ_BUFFER_BYTES];
    let recording_started = Instant::now();
    let mut live_gate = PreludeGate::new(visual_context.prelude_markers.live.clone());
    let mut replay_gate = PreludeGate::new(visual_context.prelude_markers.replay.clone());
    let mut clean_gate = PreludeGate::new(visual_context.prelude_markers.clean.clone());
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|error| error.to_string())?;
        if read == 0 {
            break;
        }
        let chunk = &buffer[..read];
        raw.write_chunk(&mut *raw_writer, chunk, DEFAULT_MAX_OUTPUT_BYTES)?;
        let live = live_gate.write(chunk);
        let replay_chunk = replay_gate.write(chunk);
        let clean = clean_gate.write(chunk);
        if let Some(writer) = &mut recording_writer {
            writer
                .write_output_until(
                    u64::try_from(recording_started.elapsed().as_micros()).unwrap_or(u64::MAX),
                    chunk,
                    Some(&live),
                    &capture_budget,
                )
                .map_err(|error| error.to_string())?;
        }
        write_stream_outputs(
            StreamOutputs {
                replay: &replay_chunk,
                clean: &clean,
            },
            &mut replay,
            &mut *replay_writer,
            &mut cleaner,
        )?;
        if let Some(latest) = &paths.semantic {
            let snapshot = cleaner.snapshot();
            *latest
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(crate::shell_output::ShellSemanticOutput {
                    version: 1,
                    arguments: visual_context.arguments.clone(),
                    command: visual_context.arguments["command"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    output: snapshot.tail,
                    output_bytes: snapshot.bytes_written,
                    output_truncated: snapshot.tail_truncated,
                    complete: false,
                });
        }
    }
    let live = live_gate.finish();
    let replay_chunk = replay_gate.finish();
    let clean = clean_gate.finish();
    write_stream_outputs(
        StreamOutputs {
            replay: &replay_chunk,
            clean: &clean,
        },
        &mut replay,
        &mut *replay_writer,
        &mut cleaner,
    )?;
    if !live.is_empty()
        && let Some(writer) = &mut recording_writer
    {
        writer
            .write_output_until(
                u64::try_from(recording_started.elapsed().as_micros()).unwrap_or(u64::MAX),
                &[],
                Some(&live),
                &capture_budget,
            )
            .map_err(|error| error.to_string())?;
    }
    let prelude_suppressed = live_gate.suppressed_prelude()
        || replay_gate.suppressed_prelude()
        || clean_gate.suppressed_prelude();
    raw_writer.flush().map_err(|error| error.to_string())?;
    replay_writer.flush().map_err(|error| error.to_string())?;
    let clean_summary = cleaner.finish().map_err(|error| error.to_string())?;
    let clean_bytes = clean_summary.tail.into_bytes();
    Ok(TerminalStreamOutput {
        clean_head: clean_summary.head,
        clean_lines: clean_summary.lines_written,
        raw: raw.limited_output(DEFAULT_MAX_OUTPUT_BYTES),
        replay: replay.limited_output(DEFAULT_MAX_OUTPUT_BYTES),
        clean: limit_output_bytes_with_original(
            &clean_bytes,
            usize::try_from(clean_summary.bytes_written).unwrap_or(usize::MAX),
            MAX_INLINE_TERMINAL_OUTPUT_BYTES,
            clean_summary.tail_truncated,
        ),
        raw_artifact_path: paths.raw,
        replay_artifact_path: paths.replay,
        clean_artifact_path: paths.clean,
        recording_path: paths.recording,
        recording_writer,
        prelude_suppressed,
    })
}

#[derive(Clone, Copy)]
struct StreamOutputs<'a> {
    replay: &'a [u8],
    clean: &'a [u8],
}

fn write_stream_outputs<W: Write>(
    outputs: StreamOutputs<'_>,
    replay: &mut RetainedStream,
    replay_writer: &mut dyn Write,
    cleaner: &mut terminal_clean::TerminalCleanWriter<&mut W>,
) -> Result<(), String> {
    if !outputs.replay.is_empty() {
        replay.write_chunk(replay_writer, outputs.replay, DEFAULT_MAX_OUTPUT_BYTES)?;
    }
    if !outputs.clean.is_empty() {
        cleaner
            .write_chunk(outputs.clean)
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn raw_artifact_path(
    artifact_dir: Option<&Path>,
    tool_call_id: &str,
) -> Result<Option<PathBuf>, String> {
    artifact_path(artifact_dir, tool_call_id, |safe_tool_call_id| {
        format!("tool-output-{safe_tool_call_id}-pty.txt")
    })
}

fn replay_artifact_path(
    artifact_dir: Option<&Path>,
    tool_call_id: &str,
) -> Result<Option<PathBuf>, String> {
    artifact_path(artifact_dir, tool_call_id, |safe_tool_call_id| {
        format!("tool-output-{safe_tool_call_id}-replay-pty.txt")
    })
}

fn recording_artifact_path(
    artifact_dir: Option<&Path>,
    tool_call_id: &str,
) -> Result<Option<PathBuf>, String> {
    artifact_path(artifact_dir, tool_call_id, |safe_tool_call_id| {
        format!("tool-output-{safe_tool_call_id}.bcsr")
    })
}

fn clean_artifact_path(
    artifact_dir: Option<&Path>,
    tool_call_id: &str,
) -> Result<Option<PathBuf>, String> {
    artifact_path(artifact_dir, tool_call_id, |safe_tool_call_id| {
        format!("tool-output-{safe_tool_call_id}-clean.txt")
    })
}

fn artifact_path(
    artifact_dir: Option<&Path>,
    tool_call_id: &str,
    name: impl FnOnce(&str) -> String,
) -> Result<Option<PathBuf>, String> {
    let Some(artifact_dir) = artifact_dir else {
        return Ok(None);
    };
    std::fs::create_dir_all(artifact_dir).map_err(|error| error.to_string())?;
    let safe_tool_call_id = tool_call_id
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect::<String>();
    Ok(Some(artifact_dir.join(name(&safe_tool_call_id))))
}

fn raw_artifact_writer(path: Option<&Path>) -> Result<Box<dyn Write + Send>, String> {
    artifact_writer(path)
}

fn clean_artifact_writer(path: Option<&Path>) -> Result<Box<dyn Write + Send>, String> {
    artifact_writer(path)
}

fn artifact_writer(path: Option<&Path>) -> Result<Box<dyn Write + Send>, String> {
    path.map_or_else(
        || Ok(Box::new(Vec::<u8>::new()) as Box<dyn Write + Send>),
        |path| {
            File::create(path)
                .map(|file| Box::new(file) as Box<dyn Write + Send>)
                .map_err(|error| error.to_string())
        },
    )
}

fn shell_recording_commit_observer(
    existing_presentation: Option<Arc<StdMutex<PrimaryPresentationPublisher>>>,
    events: &ToolEventSink,
    tool_call_id: &str,
    timeout_ms: u64,
    arguments: serde_json::Value,
    limits: bcode_plugin_sdk::TransientProgressLimits,
    cancellation: bcode_plugin_sdk::ServiceCancellation,
) -> recording::ShellRecordingCommitObserver {
    let observer = shell_capture_observer(
        existing_presentation,
        events,
        tool_call_id,
        timeout_ms,
        arguments,
        limits,
        cancellation,
    );
    Arc::new(move |commit| {
        let _ = observer(commit, None);
    })
}

fn shell_capture_observer(
    existing_presentation: Option<Arc<StdMutex<PrimaryPresentationPublisher>>>,
    events: &ToolEventSink,
    tool_call_id: &str,
    timeout_ms: u64,
    arguments: serde_json::Value,
    limits: bcode_plugin_sdk::TransientProgressLimits,
    cancellation: bcode_plugin_sdk::ServiceCancellation,
) -> ShellCaptureObserver {
    let tool_call_id = tool_call_id.to_owned();
    let publication_state = Arc::new(std::sync::atomic::AtomicU8::new(0));
    let latest_semantic = StdMutex::new(None);
    let presentation = existing_presentation.unwrap_or_else(|| {
        Arc::new(StdMutex::new(
            PrimaryPresentationPublisher::with_limits_and_cancellation(
                events.clone(),
                &tool_call_id,
                "bcode.shell",
                SHELL_RUN_SCHEMA,
                SHELL_SCHEMA_VERSION,
                bcode_tool::ToolPresentationRetention::RetainLatest,
                limits,
                cancellation,
            ),
        ))
    });
    Arc::new(move |commit, semantic| {
        let mut latest_semantic = latest_semantic
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(semantic) = semantic {
            *latest_semantic = Some(semantic);
        }
        let mut payload = json!(ShellLiveRecordingPayload {
            mode: "terminal",
            timeout_ms,
            arguments: arguments.clone(),
        });
        if let Some(semantic) = latest_semantic.as_ref() {
            payload["output"] = json!(semantic.output);
            payload["output_bytes"] = json!(semantic.output_bytes);
            payload["output_truncated"] = json!(semantic.output_truncated);
        }
        drop(latest_semantic);
        let artifact = ToolContributionArtifact {
            artifact_id: format!("{tool_call_id}-shell-run"),
            reference_key: SHELL_RECORDING_REF_KEY.to_owned(),
            content_type: Some(SHELL_RECORDING_CONTENT_TYPE.to_owned()),
            storage_uri: file_storage_uri(&commit.path)
                .unwrap_or_else(|| commit.path.display().to_string()),
            committed_bytes: commit.committed_bytes,
            revision: commit.committed_bytes,
            finalized: commit.finalized,
            availability: None,
        };
        let mut presentation = presentation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let publish_immediately = if commit.finalized {
            true
        } else if commit.committed_bytes > recording::RECORDING_HEADER_AND_START_BYTES
            && publication_state.load(std::sync::atomic::Ordering::Acquire) != 2
        {
            publication_state.store(2, std::sync::atomic::Ordering::Release);
            true
        } else if publication_state.load(std::sync::atomic::Ordering::Acquire) == 0 {
            publication_state.store(1, std::sync::atomic::Ordering::Release);
            true
        } else {
            false
        };
        if publish_immediately {
            on_this_thread(presentation.replace_with_artifact_as(
                SHELL_RUN_SCHEMA,
                SHELL_SCHEMA_VERSION,
                &payload,
                artifact,
            ))
            .is_ok()
        } else {
            on_this_thread(presentation.replace_with_artifact_as_if_ready(
                SHELL_RUN_SCHEMA,
                SHELL_SCHEMA_VERSION,
                &payload,
                artifact,
            ))
            .is_ok_and(|revision| revision.is_some())
        }
    })
}

fn emit_tool_lifecycle(events: &ToolEventSink, event: ToolInvocationLifecycleEvent) {
    let event = bcode_tool::TypedToolEvent::Lifecycle(event);
    // A command goes on without anyone who watches it.
    let _ = on_this_thread(tool_events::send(events, &event));
}

#[cfg(test)]
fn limit_output_bytes(bytes: &[u8], max_bytes: usize) -> LimitedOutput {
    limit_output_bytes_with_original(bytes, bytes.len(), max_bytes, false)
}

fn limit_output_bytes_with_original(
    bytes: &[u8],
    original_bytes: usize,
    max_bytes: usize,
    already_truncated: bool,
) -> LimitedOutput {
    let retained_len = valid_utf8_prefix_len(bytes, max_bytes.min(bytes.len()));
    let text = String::from_utf8_lossy(&bytes[..retained_len]).into_owned();
    LimitedOutput {
        text,
        original_bytes,
        retained_bytes: retained_len,
        truncated: already_truncated || retained_len < bytes.len() || bytes.len() < original_bytes,
    }
}

fn valid_utf8_prefix_len(bytes: &[u8], max_len: usize) -> usize {
    let mut len = max_len.min(bytes.len());
    while len > 0 && std::str::from_utf8(&bytes[..len]).is_err() {
        len = len.saturating_sub(1);
    }
    len
}

fn shell_run_artifact(
    tool_call_id: &str,
    result: &ShellRunResult,
    output_lines: u64,
    clean_ref: Option<ToolArtifactRef>,
    raw_ref: Option<ToolArtifactRef>,
) -> ToolInvocationResult {
    let mut metadata = serde_json::to_value(result).unwrap_or_else(|_| json!({}));
    metadata[TOOL_ARTIFACT_OUTPUT_LINES_KEY] = output_lines.into();
    ToolInvocationResult::Artifact {
        artifact: ToolArtifact {
            artifact_id: format!("{tool_call_id}-shell-run"),
            producer_plugin_id: "bcode.shell".to_string(),
            schema: SHELL_RUN_SCHEMA.to_owned(),
            schema_version: SHELL_SCHEMA_VERSION,
            tool_call_id: Some(tool_call_id.to_string()),
            title: Some("Shell run".to_string()),
            metadata,
            refs: clean_ref.into_iter().chain(raw_ref).collect(),
        },
    }
}

fn finalize_recording(
    output: &mut TerminalStreamOutput,
    started: Instant,
    status: &TerminalShellStatus,
    columns: u16,
    rows: u16,
) -> Result<Option<ToolArtifactRef>, String> {
    let Some(writer) = output.recording_writer.take() else {
        return Ok(None);
    };
    let summary = writer
        .finish(
            u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
            Some(status.exit_code),
            status.signal.clone(),
            status.timed_out,
            status.cancelled,
        )
        .map_err(|error| error.to_string())?;
    let path = output
        .recording_path
        .as_deref()
        .ok_or_else(|| "recording writer had no final path".to_owned())?;
    recording_artifact_ref(path, &summary, columns, rows).map(Some)
}

fn recording_artifact_ref(
    path: &Path,
    summary: &recording::ShellRecordingSummary,
    columns: u16,
    rows: u16,
) -> Result<ToolArtifactRef, String> {
    let content_checksum = recording_content_checksum(path).map_err(|error| error.to_string())?;
    Ok(ToolArtifactRef {
        key: SHELL_RECORDING_REF_KEY.to_owned(),
        content_type: Some(SHELL_RECORDING_CONTENT_TYPE.to_owned()),
        storage_uri: file_storage_uri(path),
        byte_len: std::fs::metadata(path).ok().map(|metadata| metadata.len()),
        metadata: Some(json!({
            "format": "bcode.shell.recording",
            "format_version": 3,
            "authoritative_replay": true,
            "columns": columns,
            "rows": rows,
            "frame_count": summary.frame_count,
            "output_bytes": summary.output_bytes,
            "checksum_sha256": summary.checksum_sha256,
            "content_checksum_sha256": content_checksum,
            "availability": "complete",
            "complete": true,
            "retention": "session_lifetime",
            "eviction": "none",
        })),
    })
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod compression_tests;

fn recording_content_checksum(path: &Path) -> std::io::Result<String> {
    use sha2::{Digest as _, Sha256};
    use std::io::Read as _;
    let mut file = std::fs::File::open(path)?;
    let mut checksum = Sha256::new();
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        checksum.update(&buffer[..count]);
    }
    Ok(hex::encode(checksum.finalize()))
}

fn clean_artifact_ref(path: &Path, output: &LimitedOutput) -> ToolArtifactRef {
    ToolArtifactRef {
        key: "clean_output".to_string(),
        content_type: Some("text/plain; charset=utf-8".to_string()),
        storage_uri: file_storage_uri(path),
        byte_len: Some(u64::try_from(output.original_bytes).unwrap_or(u64::MAX)),
        metadata: Some(json!({
            "description": "Model-oriented terminal transcript normalized by the shell plugin",
            "retained_tail_bytes": output.retained_bytes,
            "tail_truncated": output.truncated,
            "semantic_preview": { "version":1, "text":output.text, "bytes":output.original_bytes, "truncated":output.truncated },
        })),
    }
}

fn raw_artifact_ref(
    path: &Path,
    output: &LimitedOutput,
    columns: u16,
    rows: u16,
) -> ToolArtifactRef {
    ToolArtifactRef {
        key: TERMINAL_PTY_STREAM_REF_KEY.to_string(),
        content_type: Some(TERMINAL_PTY_STREAM_CONTENT_TYPE.to_string()),
        storage_uri: file_storage_uri(path),
        byte_len: Some(u64::try_from(output.retained_bytes).unwrap_or(u64::MAX)),
        metadata: Some(json!({
            "description": "Raw terminal PTY stream for display replay",
            "stream": "pty",
            "columns": columns,
            "rows": rows,
            "retained_tail_bytes": output.retained_bytes,
            "tail_truncated": output.truncated,
            "encoding": "utf-8-lossy",
        })),
    }
}

fn file_storage_uri(path: &Path) -> Option<String> {
    url::Url::from_file_path(path)
        .ok()
        .map(|uri| uri.to_string())
}

fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    #[cfg(feature = "tui")]
    let registrations = bcode_plugin_sdk::definition::ProductRegistrations {
        frontend: Some(shell_tui_registry),
        ..bcode_plugin_sdk::definition::ProductRegistrations::default()
    };
    #[cfg(not(feature = "tui"))]
    let registrations = bcode_plugin_sdk::definition::ProductRegistrations::default();
    registrations
}

/// The shell's definition declared by `manifest`: the same implementation and contracts as
/// [`plugin_definition`], for hosts and fixtures that extend its declaration.
///
/// # Errors
/// Returns an error when `manifest` is not a valid declaration of the shell's contracts.
pub fn plugin_definition_declaring(
    manifest: &str,
) -> bcode_plugin_sdk::definition::PluginResult<bcode_plugin_sdk::definition::PluginDefinition> {
    static SERVICES: &[bmux_plugin_sdk::ServiceInterfaceDescriptor] = &[
        bcode_tool::contract::SERVICE_DESCRIPTOR,
        bcode_workflow_models::contract::step::SERVICE_DESCRIPTOR,
        bcode_plugin_sdk::background_job::contract::SERVICE_DESCRIPTOR,
        view_contract::SERVICE_DESCRIPTOR,
    ];
    static PACKAGES: &[&str] = &[
        bcode_tool::bpdl::SERVICE_PACKAGES,
        bcode_workflow_models::bpdl::SERVICE_PACKAGES,
        bcode_plugin_sdk::background_job::bpdl::SERVICE_PACKAGES,
        bcode_plugin_sdk::background_job::bpdl::SERVICE_PACKAGES,
    ];
    bcode_plugin_sdk::definition::declared_plugin_definition_with_frontend::<ShellPlugin>(
        manifest,
        SERVICES,
        PACKAGES,
        product_registrations(),
    )
}

/// This plugin's product manifest, for hosts that register it without its source tree.
pub const PLUGIN_MANIFEST: &str = include_str!("../bcode-plugin.toml");

/// This crate's plugin definition (inert until the host creates an instance).
///
/// # Panics
/// Panics when the embedded declaration is invalid, which the crate's tests catch.
#[must_use]
pub fn plugin_definition() -> bcode_plugin_sdk::definition::PluginDefinition {
    plugin_definition_declaring(PLUGIN_MANIFEST)
        .expect("embedded Bcode plugin declaration must be valid")
}
bcode_plugin_sdk::__shared::packaged_entry!(plugin_definition);

/// The shell's TUI registrations: its terminal key bindings and the native visual adapter for
/// its cards.
#[cfg(feature = "tui")]
#[must_use]
pub fn shell_tui_registry() -> bcode_plugin_sdk::tui::PluginTuiRegistry {
    let mut registry = bcode_plugin_sdk::tui::PluginTuiRegistry::default();
    shell_run_tui::register_keymap(&mut registry);
    registry.register_visual_adapter(
        [
            "shell-run-request-card",
            "shell-run-terminal-card",
            "shell-semantic-output-card",
        ],
        Box::new(shell_run_tui::ShellRunTuiVisualAdapter::default()),
    );
    registry
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_plugin_sdk::definition::invocation_services::Input;

    #[cfg(unix)]
    #[test]
    fn shell_child_does_not_receive_github_oidc_minting_authority() {
        let script = "test -z \"${GITHUB_TOKEN+x}\" && test -z \"${GH_TOKEN+x}\" && test -z \"${ACTIONS_ID_TOKEN_REQUEST_TOKEN+x}\" && test -z \"${ACTIONS_ID_TOKEN_REQUEST_URL+x}\" && test \"$BCODE_TEST_PUBLIC\" = retained";
        let parent = [
            ("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "test-only-minting-token"),
            (
                "ACTIONS_ID_TOKEN_REQUEST_URL",
                "https://example.invalid/oidc",
            ),
            ("GITHUB_TOKEN", "synthetic-publication-token"),
            ("GH_TOKEN", "synthetic-cli-token"),
            ("BCODE_TEST_PUBLIC", "retained"),
        ];
        assert!(terminal_child_succeeds(script, &parent, &[]));
    }

    #[cfg(unix)]
    #[test]
    fn shell_child_does_not_receive_configured_removed_environment() {
        let script = "test -z \"${BCODE_TEST_SECRET+x}\" && test \"$BCODE_TEST_PUBLIC\" = retained";
        let parent = [
            ("BCODE_TEST_SECRET", "host-credential"),
            ("BCODE_TEST_PUBLIC", "retained"),
        ];
        assert!(terminal_child_succeeds(
            script,
            &parent,
            &["BCODE_TEST_SECRET".to_string()]
        ));
    }

    #[cfg(unix)]
    #[test]
    fn shell_child_does_not_receive_the_hosting_processs_private_environment() {
        bcode_config::host_environment::register_host_private_env([
            "BCODE_TEST_HOST_CREDENTIAL".to_owned()
        ]);
        let script =
            "test -z \"${BCODE_TEST_HOST_CREDENTIAL+x}\" && test \"$BCODE_TEST_PUBLIC\" = retained";
        let parent = [
            ("BCODE_TEST_HOST_CREDENTIAL", "database-password"),
            ("BCODE_TEST_PUBLIC", "retained"),
        ];
        assert!(terminal_child_succeeds(script, &parent, &[]));
    }

    #[test]
    fn delivered_configuration_decides_the_removed_variables() {
        let delivered = bcode_plugin_sdk::PluginConfigContext {
            config: json!({"shell": {"remove_env": ["BCODE_TEST_CONFIGURED"]}}),
            ..bcode_plugin_sdk::PluginConfigContext::default()
        };
        let config = effective_shell_config(&delivered, None).unwrap();
        let private = private_shell_environment(&config.remove_env);
        assert!(private.contains(&"BCODE_TEST_CONFIGURED".to_owned()));
        assert!(private.contains(&"GITHUB_TOKEN".to_owned()));
        let invalid = bcode_plugin_sdk::PluginConfigContext {
            config: json!({"shell": null}),
            ..bcode_plugin_sdk::PluginConfigContext::default()
        };
        assert!(effective_shell_config(&invalid, None).is_err());
    }

    #[test]
    fn a_step_can_inherit_only_what_bcode_itself_keeps_private() {
        let names = |names: &[&str]| {
            names
                .iter()
                .map(|name| (*name).to_owned())
                .collect::<Vec<_>>()
        };
        let configured = names(&["BCODE_TEST_CONFIGURED"]);
        let private = private_step_environment(&configured, &names(&["GH_TOKEN"])).unwrap();
        assert!(!private.contains(&"GH_TOKEN".to_owned()));
        assert!(private.contains(&"GITHUB_TOKEN".to_owned()));
        assert!(private.contains(&"BCODE_TEST_CONFIGURED".to_owned()));
        let refused = private_step_environment(&configured, &configured).unwrap_err();
        assert!(refused.contains("BCODE_TEST_CONFIGURED"), "{refused}");
    }

    /// The step reads the configuration of its own directory, through the plugin's service.
    #[cfg(unix)]
    #[test]
    fn a_workflow_step_does_not_inherit_the_configured_variables() {
        use bcode_workflow_models::contract::step::v1::WorkflowStep as _;
        use bcode_workflow_models::contract::step::{StepRunRequest, StepRunResponse};

        // Cargo sets both for every test, so the command would inherit them.
        assert!(std::env::var_os("CARGO_PKG_NAME").is_some());
        assert!(std::env::var_os("CARGO_PKG_VERSION").is_some());
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("bcode.toml"),
            "[tools.shell]\nremove_env = [\"CARGO_PKG_NAME\"]\n",
        )
        .unwrap();
        let run = |key: &str, inherit_env: &[&str]| {
            let mut request = StepRunRequest {
                kind: crate::workflow_step::EXEC_KIND.into(),
                version: 1,
                run_id: "run".into(),
                task_id: key.into(),
                step_key: None,
                idempotency_key: key.into(),
                input: serde_json::Value::Null,
                config: json!({
                    "command": "printf '%s,%s' \"${CARGO_PKG_NAME+set}\" \"${CARGO_PKG_VERSION+set}\"",
                    "inherit_env": inherit_env,
                }),
                resume: None,
                working_directory: Some(directory.path().to_string_lossy().into_owned()),
            };
            loop {
                let call = Call::detached();
                let answer = futures::executor::block_on(ShellPlugin.run(&call, request.clone()));
                match answer.unwrap() {
                    StepRunResponse::Pending { handle, .. } => request.resume = Some(handle),
                    settled => return settled,
                }
            }
        };
        let StepRunResponse::Completed { output } = run("wiring-removed", &[]) else {
            panic!("the command completes at once");
        };
        assert_eq!(output["stdout"], ",set");
        let StepRunResponse::Failed { code, message, .. } =
            run("wiring-refused", &["CARGO_PKG_NAME"])
        else {
            panic!("a configured variable is not inherited");
        };
        assert_eq!(code, "shell_configuration");
        assert!(message.contains("remove_env"), "{message}");
    }

    /// Run `script` on a terminal as shell commands run, with `parent` standing in for
    /// variables the plugin process inherited and `configured` removed variables.
    #[cfg(unix)]
    fn terminal_child_succeeds(
        script: &str,
        parent: &[(&str, &str)],
        configured: &[String],
    ) -> bool {
        // The process environment is shared by every test, so inherited variables are
        // simulated by setting them on the command before the removals apply.
        let mut command = bmux_pty::PtyCommand::new("/bin/sh").args(["-c", script]);
        for (name, value) in parent {
            command = command.env(name, value);
        }
        for name in private_shell_environment(configured) {
            command = command.env_remove(name);
        }
        let mut process = command.spawn(bmux_pty::PtySize::new(80, 24)).unwrap();
        process
            .events()
            .find_map(|event| match event {
                bmux_pty::PtyEvent::Exited(exit) => Some(exit.success()),
                _ => None,
            })
            .unwrap_or(false)
    }

    #[cfg(unix)]
    #[test]
    fn host_shell_configuration_bypasses_repository_and_fails_closed() {
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(workspace.path().join("bcode.toml"), "invalid TOML !!!").unwrap();
        let mut context = ProductInvocationContext::default();
        let invoke = |context: &ProductInvocationContext| {
            let request = ToolInvocationRequest {
                tool_call_id: "test-active-resize".to_string(),
                name: "shell.run".to_string(),
                arguments: json!({"command": "printf executed > marker"}),
                preparation_descriptor: serde_json::to_value(ShellPreparationDescriptor {
                    workspace_root: Some(workspace.path().to_path_buf()),
                    artifact_root: Some(workspace.path().to_path_buf()),
                    bcode_runtime: None,
                    session_id: None,
                    timeout_ms: 5_000,
                })
                .unwrap(),
            };
            futures::executor::block_on(run_tool(context.clone(), unobserved(), request))
        };
        for invalid in [
            json!(null),
            json!("private-invalid-value"),
            json!({"env": {"mode": "private-invalid-value"}}),
        ] {
            context.config.config = json!({"shell": invalid});
            let response = invoke(&context);
            assert!(response.is_error);
            assert_eq!(
                response.output,
                "invalid host-delivered shell configuration"
            );
            assert!(!workspace.path().join("marker").exists());
        }
        context.config.config = json!({"shell": {"env": {"mode": "inherit"}}});
        let response = invoke(&context);
        assert!(!response.is_error, "{}", response.output);
        assert_eq!(
            std::fs::read(workspace.path().join("marker")).unwrap(),
            b"executed"
        );
    }

    fn preparation_request_with_context(
        arguments: serde_json::Value,
        host_context: Vec<bcode_tool::ToolHostContextEntry>,
    ) -> bcode_tool::ToolPreparationRequest {
        bcode_tool::ToolPreparationRequest {
            invocation: bcode_tool::ToolInvocationDescriptor {
                invocation_id: "prepare-test".to_owned(),
                tool_name: "shell.run".to_owned(),
                arguments,
            },
            host_context,
        }
    }

    fn preparation_request(arguments: serde_json::Value) -> bcode_tool::ToolPreparationRequest {
        preparation_request_with_context(arguments, Vec::new())
    }

    #[test]
    #[cfg(unix)]
    fn unix_shell_propagates_pipeline_failure() {
        let status = std::process::Command::new(shell_program())
            .args(shell_args("false | true"))
            .status()
            .expect("run pipeline");
        assert_eq!(status.code(), Some(1));
    }

    #[test]
    #[cfg(windows)]
    fn windows_shell_plan_uses_cmd_contract() {
        assert_eq!(shell_program(), "cmd");
        assert_eq!(
            shell_args("echo windows-smoke"),
            ["/C", "echo windows-smoke"]
        );
    }

    #[test]
    fn shell_preparation_serializes_owner_resolved_workspace_and_artifact_roots() {
        let response = prepare_shell_tool(&preparation_request_with_context(
            serde_json::json!({"command": "printf hello"}),
            vec![
                bcode_tool::ToolHostContextEntry {
                    schema: bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA.to_owned(),
                    schema_version: bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION,
                    payload: serde_json::json!({"working_directory": std::env::temp_dir().join("workspace")}),
                },
                bcode_tool::ToolHostContextEntry {
                    schema: bcode_tool::TOOL_ARTIFACT_CONTEXT_SCHEMA.to_owned(),
                    schema_version: bcode_tool::TOOL_ARTIFACT_CONTEXT_SCHEMA_VERSION,
                    payload: serde_json::json!({"root": std::env::temp_dir().join("artifacts/session-1")}),
                },
            ],
        ));
        let prepared = response.expect("preparation response");

        assert_eq!(
            serde_json::from_value::<ShellPreparationDescriptor>(prepared.descriptor)
                .expect("Shell descriptor"),
            ShellPreparationDescriptor {
                workspace_root: Some(std::env::temp_dir().join("workspace")),
                artifact_root: Some(std::env::temp_dir().join("artifacts/session-1")),
                bcode_runtime: None,
                session_id: None,
                timeout_ms: DEFAULT_SHELL_TIMEOUT_MS,
            }
        );

        let explicit = prepare_shell_tool(&preparation_request(serde_json::json!({
            "command": "printf hello",
            "timeout_ms": 1_234,
        })));
        let prepared = explicit.expect("explicit timeout preparation response");
        assert_eq!(
            serde_json::from_value::<ShellPreparationDescriptor>(prepared.descriptor)
                .expect("Shell descriptor")
                .timeout_ms,
            1_234
        );
    }

    #[test]
    fn shell_preparation_rejects_relative_artifact_root() {
        let response = prepare_shell_tool(&preparation_request_with_context(
            serde_json::json!({"command": "printf hello"}),
            vec![bcode_tool::ToolHostContextEntry {
                schema: bcode_tool::TOOL_ARTIFACT_CONTEXT_SCHEMA.to_owned(),
                schema_version: bcode_tool::TOOL_ARTIFACT_CONTEXT_SCHEMA_VERSION,
                payload: serde_json::json!({"root": "relative"}),
            }],
        ));

        let error = response
            .expect_err("invalid preparation")
            .error
            .expect("invalid preparation error");
        assert_eq!(error.code, "invalid_preparation");
        assert!(error.message.contains("must be absolute"));
    }

    fn prepared_metadata(
        arguments: serde_json::Value,
    ) -> bcode_agent_profile::ToolPolicyAuthorizationMetadata {
        let prepared = prepare_shell_tool(&preparation_request(arguments))
            .expect("preparation response should decode");
        bcode_agent_profile::tool_policy_authorization_metadata(
            &prepared.authorization,
            "shell.run",
        )
        .expect("authorization metadata should decode")
    }

    #[test]
    fn shell_preparation_encodes_complete_incomplete_and_invalid_analysis() {
        let complete = prepared_metadata(serde_json::json!({"command": "printf hello"}));
        let bcode_agent_profile::ToolPolicyOperation::Command {
            analysis,
            analysis_error,
            ..
        } = complete.operation
        else {
            panic!("shell preparation must produce command policy");
        };
        assert!(analysis.is_some_and(|analysis| analysis.completeness.is_complete()));
        assert!(analysis_error.is_none());

        let incomplete = prepared_metadata(serde_json::json!({
            "command": "cmd=printf; \"$cmd\" hello"
        }));
        let bcode_agent_profile::ToolPolicyOperation::Command {
            analysis,
            analysis_error,
            ..
        } = incomplete.operation
        else {
            panic!("shell preparation must produce command policy");
        };
        assert!(analysis.is_some_and(|analysis| !analysis.completeness.is_complete()));
        assert!(analysis_error.is_none());

        for arguments in [
            serde_json::Value::Null,
            serde_json::json!({"command": 7}),
            serde_json::json!({"command": "if true; then"}),
        ] {
            let invalid = prepared_metadata(arguments);
            let bcode_agent_profile::ToolPolicyOperation::Command {
                analysis,
                analysis_error,
                ..
            } = invalid.operation
            else {
                panic!("shell preparation must produce command policy");
            };
            assert!(analysis.is_none());
            assert!(analysis_error.is_some());
        }
    }

    #[test]
    fn shell_request_uses_primary_presentation_without_definition_ui() {
        let encoded =
            serde_json::to_value(shell_tool_definition()).expect("tool definition encodes");
        assert!(encoded.get("ui").is_none());
    }

    use std::sync::Mutex;

    #[test]
    fn shell_catalog_preparation_accepts_missing_command() {
        let definition = shell_tool_definition();
        let request = bcode_tool::ToolPreparationRequest {
            invocation: bcode_tool::ToolInvocationDescriptor {
                invocation_id: "catalog".to_owned(),
                tool_name: definition.name,
                arguments: serde_json::Value::Null,
            },
            host_context: Vec::new(),
        };
        let bcode_plugin_sdk::ToolPolicyOperation::Command {
            command,
            analysis,
            analysis_error,
        } = shell_policy_operation(&request)
        else {
            panic!("shell owner must produce command policy");
        };
        assert!(command.is_none());
        assert!(analysis.is_none());
        assert!(analysis_error.is_some());
    }

    #[test]
    fn redirections_are_declared_from_the_directory_the_command_runs_in() {
        let command = "cat < in > /tmp/out 2>&1";
        for (cwd, expected) in [
            (None, "in"),
            (Some("."), "in"),
            (Some("/work"), "in"),
            (Some("/work/secret"), "secret/in"),
            (Some("secret"), "secret/in"),
            (Some("../other"), "../other/in"),
            (Some("/other"), "/other/in"),
        ] {
            let mut arguments = serde_json::json!({"command": command});
            if let Some(cwd) = cwd {
                arguments["cwd"] = cwd.into();
            }
            let request = bcode_tool::ToolPreparationRequest {
                invocation: bcode_tool::ToolInvocationDescriptor {
                    invocation_id: "call".to_owned(),
                    tool_name: SHELL_RUN_TOOL_NAME.to_owned(),
                    arguments,
                },
                host_context: vec![bcode_tool::ToolHostContextEntry {
                    schema: bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA.to_owned(),
                    schema_version: bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION,
                    payload: serde_json::json!({"working_directory": "/work"}),
                }],
            };
            let bcode_plugin_sdk::ToolPolicyOperation::Command {
                analysis: Some(analysis),
                ..
            } = shell_policy_operation(&request)
            else {
                panic!("an analyzed command");
            };
            let paths = analysis
                .redirections
                .iter()
                .map(|redirection| {
                    let path = redirection.static_path.as_deref().expect("a static path");
                    Path::new(path).components().collect::<PathBuf>()
                })
                .collect::<Vec<_>>();
            assert_eq!(
                paths,
                [expected, "/tmp/out", "1"].map(PathBuf::from),
                "{cwd:?}"
            );
        }
    }

    #[test]
    fn shell_owner_prepares_exact_command_without_generic_extractors() {
        let definition = shell_tool_definition();
        let request = bcode_tool::ToolPreparationRequest {
            invocation: bcode_tool::ToolInvocationDescriptor {
                invocation_id: "call".to_owned(),
                tool_name: definition.name,
                arguments: serde_json::json!({"command": "printf hello"}),
            },
            host_context: Vec::new(),
        };
        let identity = shell_policy_identity();
        assert_eq!(
            identity.compatibility_aliases,
            vec![bcode_tool::ToolCompatibilityAlias::new("claude", "Bash")]
        );
        assert_eq!(identity.capabilities, vec!["shell.run", "process.execute"]);
        assert_eq!(identity.permission_category.as_deref(), Some("command"));
        let bcode_plugin_sdk::ToolPolicyOperation::Command {
            command,
            analysis,
            analysis_error,
        } = shell_policy_operation(&request)
        else {
            panic!("shell owner must produce a command operation");
        };
        assert_eq!(command.as_deref(), Some("printf hello"));
        assert!(analysis.is_some_and(|analysis| analysis.completeness.is_complete()));
        assert!(analysis_error.is_none());
    }

    #[test]
    fn effective_presentation_is_forwarded_without_changing_operation_facts() {
        let arguments = ShellRunArguments {
            background: None,
            leave_running: None,
            env_mode: None,
            command: "python -c 'print(1)'".to_owned(),
            cwd: Some(PathBuf::from("/tmp/workspace")),
            timeout_ms: Some(1200),
            columns: Some(80),
            rows: Some(24),
            format_commands: Some(true),
        };
        let mut payload = serde_json::to_value(&arguments).unwrap();
        let original = payload.clone();
        payload["presentation_policy"] = json!({"version": 99});
        let config = ShellToolOutputConfig {
            format_commands: false,
            presentation: bcode_config::ShellOutputPresentationPolicy {
                python: false,
                max_regions: 2,
                ..bcode_config::ShellOutputPresentationPolicy::default()
            },
            ..ShellToolOutputConfig::default()
        };
        let (format_commands, effective) =
            shell_presentation_options(&arguments, &config, &mut payload).unwrap();
        assert!(format_commands && effective.enabled);
        assert!(!effective.python);
        assert_eq!(effective.max_regions, 2);
        assert_eq!(
            serde_json::from_value::<bcode_config::ShellOutputPresentationPolicy>(
                payload["presentation_policy"].clone()
            )
            .unwrap(),
            effective
        );
        for key in ["command", "cwd", "timeout_ms", "columns", "rows"] {
            assert_eq!(payload[key], original[key]);
        }
    }

    #[test]
    fn shell_request_payload_serializes_for_primary_presentation() {
        let arguments = ShellRunArguments {
            background: None,
            leave_running: None,
            env_mode: None,
            command: "echo test".to_owned(),
            cwd: None,
            timeout_ms: None,
            columns: None,
            rows: None,
            format_commands: None,
        };
        let payload = serde_json::to_value(arguments).expect("arguments encode");
        assert_eq!(payload["command"], "echo test");
    }

    #[test]
    fn shell_primary_presentation_keeps_identity_generation_and_revision_across_schema_change() {
        let (emitter, events) = bcode_plugin_sdk::tool_events::recording();
        let presentation = Arc::new(StdMutex::new(
            PrimaryPresentationPublisher::with_limits_and_cancellation(
                emitter.clone(),
                "call-continuity",
                "bcode.shell",
                "bcode.tool.request.shell.run",
                SHELL_SCHEMA_VERSION,
                bcode_tool::ToolPresentationRetention::RetainLatest,
                bcode_plugin_sdk::TransientProgressLimits::default(),
                bcode_plugin_sdk::ServiceCancellation::default(),
            ),
        ));
        let arguments = serde_json::json!({
            "command": "printf hello",
            "cwd": "/tmp/project",
            "timeout_ms": 30_000,
            "format_commands": true,
            "columns": 100,
            "rows": 30
        });
        on_this_thread(
            presentation
                .lock()
                .expect("presentation")
                .replace(&arguments),
        )
        .expect("request presentation");
        let observer = shell_recording_commit_observer(
            Some(Arc::clone(&presentation)),
            &emitter,
            "call-continuity",
            30_000,
            arguments.clone(),
            bcode_plugin_sdk::TransientProgressLimits::default(),
            bcode_plugin_sdk::ServiceCancellation::default(),
        );
        observer(recording::ShellRecordingCommit {
            path: PathBuf::from("call-continuity.bcsr.partial"),
            committed_bytes: recording::RECORDING_HEADER_AND_START_BYTES,
            finalized: false,
        });
        observer(recording::ShellRecordingCommit {
            path: PathBuf::from("call-continuity.bcsr"),
            committed_bytes: recording::RECORDING_HEADER_AND_START_BYTES + 10,
            finalized: true,
        });

        let updates = events.presentations();
        assert_eq!(updates.len(), 3);
        assert_eq!(updates[0].schema, "bcode.tool.request.shell.run");
        assert!(
            updates[1..]
                .iter()
                .all(|update| update.schema == SHELL_RUN_SCHEMA)
        );
        assert!(updates.iter().all(|update| {
            update.invocation_id == "call-continuity"
                && update.identity == bcode_tool::ToolPresentationIdentity::Primary
                && update.generation == 0
                && update.retention == bcode_tool::ToolPresentationRetention::RetainLatest
        }));
        assert_eq!(
            updates
                .iter()
                .map(|update| update.revision)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        for update in &updates[1..] {
            assert_eq!(update.payload["arguments"], arguments);
            assert_eq!(update.payload["timeout_ms"], 30_000);
            assert!(update.artifact.is_some());
        }
        assert!(
            updates[2]
                .artifact
                .as_ref()
                .is_some_and(|artifact| artifact.finalized)
        );
    }

    #[test]
    fn shell_recording_publishes_first_output_revision_without_waiting_for_cadence() {
        let (emitter, events) = bcode_plugin_sdk::tool_events::recording();
        let observer = shell_recording_commit_observer(
            None,
            &emitter,
            "live-recording",
            DEFAULT_SHELL_TIMEOUT_MS,
            serde_json::json!({"command": "printf hello"}),
            bcode_plugin_sdk::TransientProgressLimits {
                max_encoded_bytes: bcode_plugin_sdk::DEFAULT_TRANSIENT_PROGRESS_MAX_ENCODED_BYTES,
                min_interval_ms: 60_000,
            },
            bcode_plugin_sdk::ServiceCancellation::default(),
        );
        let path = PathBuf::from("live-recording.bcsr.partial");
        observer(recording::ShellRecordingCommit {
            path: path.clone(),
            committed_bytes: recording::RECORDING_HEADER_AND_START_BYTES,
            finalized: false,
        });
        observer(recording::ShellRecordingCommit {
            path,
            committed_bytes: recording::RECORDING_HEADER_AND_START_BYTES + 1,
            finalized: false,
        });

        let revisions = events
            .presentations()
            .into_iter()
            .filter_map(|update| update.artifact)
            .map(|artifact| artifact.revision)
            .collect::<Vec<_>>();
        assert_eq!(
            revisions,
            vec![
                recording::RECORDING_HEADER_AND_START_BYTES,
                recording::RECORDING_HEADER_AND_START_BYTES + 1,
            ]
        );
    }

    #[test]
    fn recording_and_semantic_updates_keep_one_artifact_bearing_primary() {
        for together in [false, true] {
            let (emitter, events) = bcode_plugin_sdk::tool_events::recording();
            let semantic = Arc::new(StdMutex::new(None));
            let latest = Arc::new(StdMutex::new(None));
            let updates = TerminalCaptureUpdates {
                semantic: Arc::clone(&semantic),
                presentation: None,
                latest: Arc::clone(&latest),
                recording: std::cell::RefCell::new(None),
                recording_pending: std::cell::Cell::new(false),
                observer: shell_capture_observer(
                    None,
                    &emitter,
                    "combined-capture",
                    DEFAULT_SHELL_TIMEOUT_MS,
                    json!({"command": "printf first"}),
                    bcode_plugin_sdk::TransientProgressLimits {
                        min_interval_ms: 0,
                        ..bcode_plugin_sdk::TransientProgressLimits::default()
                    },
                    bcode_plugin_sdk::ServiceCancellation::default(),
                ),
            };
            let commit = recording::ShellRecordingCommit {
                path: PathBuf::from("combined.bcsr.partial"),
                committed_bytes: recording::RECORDING_HEADER_AND_START_BYTES + 10,
                finalized: false,
            };
            *latest.lock().expect("commit") = Some(commit.clone());
            if !together {
                updates.publish();
            }
            *semantic.lock().expect("semantic") = Some(crate::shell_output::ShellSemanticOutput {
                version: 1,
                command: "printf first".into(),
                arguments: json!({"command": "printf first"}),
                output: "first\n".into(),
                output_bytes: 6,
                output_truncated: false,
                complete: false,
            });
            updates.publish();
            let publication_count = events.all().len();
            updates.publish();
            assert_eq!(events.all().len(), publication_count);
            // Commit-only publication must retain the most recent plain semantic snapshot.
            *latest.lock().expect("commit") = Some(recording::ShellRecordingCommit {
                path: PathBuf::from("combined.bcsr"),
                finalized: true,
                ..commit
            });
            updates.publish();
            let updates = events.presentations();
            assert_eq!(updates.len(), if together { 2 } else { 3 });
            for update in &updates {
                assert_eq!(update.schema, SHELL_RUN_SCHEMA);
                assert_eq!(
                    update.identity,
                    bcode_tool::ToolPresentationIdentity::Primary
                );
                assert_eq!(update.generation, 0);
                let artifact = update.artifact.as_ref().expect("recording retained");
                assert_eq!(artifact.reference_key, SHELL_RECORDING_REF_KEY);
                assert_eq!(artifact.committed_bytes, commit.committed_bytes);
            }
            for update in &updates[updates.len() - 2..] {
                assert_eq!(update.payload["output"], "first\n");
                assert_eq!(update.payload["output_bytes"], 6);
                assert_eq!(update.payload["output_truncated"], false);
            }
            assert!(
                !updates[updates.len() - 2]
                    .artifact
                    .as_ref()
                    .unwrap()
                    .finalized
            );
            assert!(updates.last().unwrap().artifact.as_ref().unwrap().finalized);
            assert!(
                updates
                    .windows(2)
                    .all(|pair| pair[1].revision == pair[0].revision + 1)
            );
        }
    }

    #[test]
    fn recording_output_after_first_commit_obeys_cadence_but_finalization_does_not() {
        let (emitter, events) = bcode_plugin_sdk::tool_events::recording();
        let observer = shell_recording_commit_observer(
            None,
            &emitter,
            "paced-recording",
            DEFAULT_SHELL_TIMEOUT_MS,
            json!({"command": "stream"}),
            bcode_plugin_sdk::TransientProgressLimits {
                min_interval_ms: 60_000,
                ..bcode_plugin_sdk::TransientProgressLimits::default()
            },
            bcode_plugin_sdk::ServiceCancellation::default(),
        );
        for delta in 0..100 {
            observer(recording::ShellRecordingCommit {
                path: PathBuf::from("paced.bcsr.partial"),
                committed_bytes: recording::RECORDING_HEADER_AND_START_BYTES + delta,
                finalized: false,
            });
        }
        assert_eq!(events.all().len(), 2);
        observer(recording::ShellRecordingCommit {
            path: PathBuf::from("paced.bcsr"),
            committed_bytes: recording::RECORDING_HEADER_AND_START_BYTES + 100,
            finalized: true,
        });
        assert_eq!(events.all().len(), 3);
        let last = events.presentations().pop().expect("final presentation");
        let artifact = last.artifact.expect("final recording");
        assert!(artifact.finalized);
        assert_eq!(
            artifact.committed_bytes,
            recording::RECORDING_HEADER_AND_START_BYTES + 100
        );
    }

    struct TimedEvent {
        event: bcode_tool::ToolEvent,
        observed_at: Instant,
    }

    /// Accepts events nobody watches.
    fn unobserved() -> ToolEventSink {
        ToolEventSink::new(|_| Ok(()))
    }

    /// One shell input with `payload`.
    fn shell_input(payload: serde_json::Value) -> Input {
        Input {
            input_id: "input".to_owned(),
            producer_id: "bcode.shell".to_owned(),
            schema: SHELL_INVOCATION_INPUT_SCHEMA.to_owned(),
            schema_version: SHELL_SCHEMA_VERSION,
            payload,
        }
    }

    /// Send `payloads` once the command has had `delay` to start.
    fn send_inputs(
        delay: Duration,
        payloads: impl IntoIterator<Item = serde_json::Value> + Send + 'static,
    ) -> StdMutex<Inputs> {
        let (sender, inputs) = tokio::sync::mpsc::channel(8);
        std::thread::spawn(move || {
            std::thread::sleep(delay);
            for payload in payloads {
                sender
                    .blocking_send(Ok(shell_input(payload)))
                    .expect("the command takes input");
            }
        });
        StdMutex::new(inputs)
    }
    fn isolated_config_environment(name: &str) -> bcode_config::ConfigEnvironmentSnapshot {
        let root = std::env::temp_dir().join(format!(
            "bcode-shell-plugin-{name}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time should be after epoch")
                .as_nanos()
        ));
        bcode_config::ConfigEnvironmentSnapshot::isolated(root)
    }

    fn shell_result_from_artifact(response: &ToolInvocationResponse) -> Option<ShellRunResult> {
        let Some(ToolInvocationResult::Artifact { artifact }) = &response.result else {
            return None;
        };
        if artifact.schema != SHELL_RUN_SCHEMA {
            return None;
        }
        serde_json::from_value(artifact.metadata.clone()).ok()
    }

    fn test_limited_output() -> LimitedOutput {
        LimitedOutput {
            text: String::new(),
            original_bytes: 12,
            retained_bytes: 12,
            truncated: false,
        }
    }

    #[cfg(unix)]
    #[test]
    fn clean_artifact_ref_uses_encoded_file_uri() {
        let output = test_limited_output();
        let reference = clean_artifact_ref(Path::new("/tmp/bcode shell #output%?.txt"), &output);

        assert_eq!(
            reference.storage_uri.as_deref(),
            Some("file:///tmp/bcode%20shell%20%23output%25%3F.txt")
        );
    }

    #[cfg(unix)]
    #[test]
    fn clean_artifact_ref_file_uri_round_trips_unicode_path() {
        let path = Path::new("/tmp/bcode café output.txt");
        let reference = clean_artifact_ref(path, &test_limited_output());
        let uri = reference
            .storage_uri
            .as_deref()
            .and_then(|value| url::Url::parse(value).ok())
            .expect("file uri should parse");

        assert_eq!(uri.scheme(), "file");
        assert_eq!(uri.to_file_path().expect("uri should become path"), path);
    }

    #[test]
    fn clean_artifact_ref_omits_storage_uri_for_relative_path() {
        let reference = clean_artifact_ref(
            Path::new("relative/path with spaces.txt"),
            &test_limited_output(),
        );

        assert_eq!(reference.storage_uri, None);
        assert_eq!(reference.key, "clean_output");
        assert_eq!(reference.byte_len, Some(12));
    }

    #[test]
    fn raw_artifact_ref_records_terminal_replay_metadata() {
        let reference = raw_artifact_ref(
            Path::new("/tmp/raw-pty.txt"),
            &test_limited_output(),
            80,
            24,
        );

        assert_eq!(reference.key, TERMINAL_PTY_STREAM_REF_KEY);
        assert_eq!(
            reference.content_type.as_deref(),
            Some(TERMINAL_PTY_STREAM_CONTENT_TYPE)
        );
        assert_eq!(reference.byte_len, Some(12));
        let metadata = reference.metadata.expect("metadata should exist");
        assert_eq!(metadata["stream"], "pty");
        assert_eq!(metadata["columns"], 80);
        assert_eq!(metadata["rows"], 24);
    }

    #[test]
    fn shell_run_schema_does_not_expose_terminal_toggle() {
        let tools = list_tools();
        let shell_run = tools
            .tools
            .iter()
            .find(|tool| tool.name == "shell.run")
            .expect("shell.run tool should be listed");
        let properties = shell_run
            .input_schema
            .get("properties")
            .and_then(serde_json::Value::as_object)
            .expect("schema should have object properties");

        assert!(!properties.contains_key("terminal"));
        assert!(shell_run.description.contains("non-interactive"));
        assert!(shell_run.description.contains("git --no-pager"));
    }

    #[test]
    fn listed_shell_run_tool_documents_pty_lifetime_and_detachment() {
        let tools = list_tools();
        let shell_run = tools
            .tools
            .iter()
            .find(|tool| tool.name == "shell.run")
            .expect("shell.run tool should be listed");

        assert!(
            shell_run.description.contains("PTY closes")
                && shell_run.description.contains("SIGHUP"),
            "shell.run description must document PTY close and SIGHUP lifetime: {}",
            shell_run.description
        );
        assert!(
            shell_run.description.contains("nohup")
                && shell_run.description.contains("background: true")
                && shell_run.description.contains("shell.job"),
            "shell.run description must document why nohup is insufficient and how to run in the background: {}",
            shell_run.description
        );
    }

    #[cfg(unix)]
    #[test]
    fn commands_reach_the_exact_bcode_serving_the_invocation() {
        use std::os::unix::fs::PermissionsExt as _;

        let environment = isolated_config_environment("bcode-runtime");
        let root = tempfile::tempdir().unwrap();
        // The pinned image has an arbitrary name; only the published entry is called `bcode`.
        let executable = root.path().join("images").join("bcode-pinned-image");
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        std::fs::write(&executable, "#!/bin/sh\necho exact-bcode \"$@\"\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cli_directory = root.path().join("cli");
        std::fs::create_dir_all(&cli_directory).unwrap();
        std::os::unix::fs::symlink(&executable, cli_directory.join("bcode")).unwrap();
        let runtime = bcode_tool::ToolBcodeRuntimeContext {
            executable: Some(executable.clone()),
            cli_directory: Some(cli_directory),
            state_root: root.path().join("state"),
            session_store: None,
            config_file: Some(root.path().join("bcode.toml")),
            session_id: "session-under-test".into(),
        };

        // The deadline is judged by a clock that never moves: the command finishes on its own,
        // however slowly a loaded machine starts the shell.
        let now = Instant::now();
        let response = run_terminal_shell_command_with_clock(
            unobserved(),
            &bcode_plugin_sdk::ServiceCancellation::default(),
            bcode_plugin_sdk::TransientProgressLimits::default(),
            "test-bcode-runtime",
            &ShellRunArguments {
                background: None,
                leave_running: None,
            env_mode: None,
                command: "bcode --version; printf '%s|%s|%s|%s\\n' \"$BCODE_EXECUTABLE\" \"$BCODE_STATE_DIR\" \"$BCODE_CONFIG\" \"$BCODE_SESSION_ID\"".to_string(),
                cwd: None,
                timeout_ms: Some(5_000),
                columns: None,
                rows: None,
                format_commands: None,
            },
            json!({}),
            TerminalRunPaths {
                bcode_runtime: Some(&runtime),
                session_cwd: None,
                artifact_dir: None,
                inputs: None,
                primary_presentation: None,
            },
            &environment,
            &crate::wait_clock::WaitClock::injected(move || now),
        );

        assert!(!response.is_error, "{}", response.output);
        assert!(
            response.output.contains("exact-bcode --version"),
            "{}",
            response.output
        );
        let expected = format!(
            "{}|{}|{}|session-under-test",
            executable.display(),
            root.path().join("state").display(),
            root.path().join("bcode.toml").display(),
        );
        assert!(response.output.contains(&expected), "{}", response.output);
    }

    #[test]
    fn runtime_environment_prefixes_the_search_path_without_dropping_it() {
        let runtime = bcode_tool::ToolBcodeRuntimeContext {
            executable: Some(PathBuf::from("/images/bcode-x")),
            cli_directory: Some(PathBuf::from("/state/runtime/cli/abc")),
            state_root: PathBuf::from("/state"),
            session_store: None,
            config_file: None,
            session_id: "s".into(),
        };
        let inherited = std::env::join_paths(["/usr/bin", "/bin"]).unwrap();
        let environment = bcode_runtime_environment(&runtime, Some(inherited));
        let path = environment
            .iter()
            .find(|(name, _)| *name == "PATH")
            .map(|(_, value)| std::env::split_paths(value).collect::<Vec<_>>())
            .expect("PATH");
        assert_eq!(
            path,
            ["/state/runtime/cli/abc", "/usr/bin", "/bin"].map(PathBuf::from)
        );
        assert!(!environment.iter().any(|(name, _)| *name == "BCODE_CONFIG"));

        let without_directory = bcode_tool::ToolBcodeRuntimeContext {
            cli_directory: None,
            ..runtime
        };
        assert!(
            !bcode_runtime_environment(&without_directory, None)
                .iter()
                .any(|(name, _)| *name == "PATH")
        );
    }

    #[test]
    fn a_daemon_without_an_executable_still_exports_its_state_and_session() {
        let runtime = bcode_tool::ToolBcodeRuntimeContext {
            executable: None,
            cli_directory: None,
            state_root: PathBuf::from("/state"),
            session_store: Some(PathBuf::from("/store")),
            config_file: None,
            session_id: "s".into(),
        };
        assert_eq!(
            bcode_runtime_environment(&runtime, Some("/usr/bin".into())),
            [
                ("BCODE_STATE_DIR", "/state".into()),
                ("BCODE_SESSION_ID", "s".into()),
                ("BCODE_SESSION_STORE_DIR", "/store".into()),
            ]
        );
        // One inherited from the shell of another daemon must not pass for this daemon's.
        assert!(private_shell_environment(&[]).contains(&"BCODE_EXECUTABLE".to_owned()));
        for name in ["BCODE_CONFIG", "BCODE_CONFIG_TOML", "BCODE_MODEL_PROFILE"] {
            assert!(private_shell_environment(&[]).contains(&name.to_owned()));
        }
    }

    #[test]
    fn relative_runtime_context_paths_are_rejected() {
        let mut request = bcode_tool::ToolPreparationRequest {
            invocation: bcode_tool::ToolInvocationDescriptor {
                invocation_id: "i".into(),
                tool_name: "shell.run".into(),
                arguments: json!({"command": "true"}),
            },
            host_context: vec![bcode_tool::ToolHostContextEntry {
                schema: bcode_tool::TOOL_BCODE_RUNTIME_CONTEXT_SCHEMA.into(),
                schema_version: bcode_tool::TOOL_BCODE_RUNTIME_CONTEXT_SCHEMA_VERSION,
                payload: json!({
                    "executable": "bcode",
                    "state_root": "/state",
                    "session_id": "s",
                }),
            }],
        };
        assert!(shell_bcode_runtime_context(&request).is_err());
        request.host_context[0].payload["executable"] = json!("/images/bcode");
        assert_eq!(
            shell_bcode_runtime_context(&request)
                .unwrap()
                .and_then(|context| context.executable),
            Some(PathBuf::from("/images/bcode"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn timeout_terminates_shell_process_group() {
        let environment = isolated_config_environment("timeout");
        let started = Instant::now();
        let response = run_terminal_shell_command_with_environment(
            unobserved(),
            &bcode_plugin_sdk::ServiceCancellation::default(),
            bcode_plugin_sdk::TransientProgressLimits::default(),
            "test",
            &ShellRunArguments {
                background: None,
                leave_running: None,
                env_mode: None,
                command: "sh -c 'trap \"\" HUP TERM; sleep 5' | cat".to_string(),
                cwd: None,
                timeout_ms: Some(100),
                columns: None,
                rows: None,
                format_commands: None,
            },
            json!({}),
            TerminalRunPaths {
                bcode_runtime: None,
                session_cwd: None,
                artifact_dir: None,
                inputs: None,
                primary_presentation: None,
            },
            &environment,
        );

        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(response.is_error);
        assert!(response.output.contains("\"timed_out\":true"));
    }

    #[cfg(unix)]
    #[test]
    fn timeout_reaches_workers_in_their_own_process_group() {
        let environment = isolated_config_environment("timeout-own-group");
        let directory = tempfile::tempdir().expect("directory");
        let response = run_terminal_shell_command_with_environment(
            unobserved(),
            &bcode_plugin_sdk::ServiceCancellation::default(),
            bcode_plugin_sdk::TransientProgressLimits::default(),
            "test-timeout-own-group",
            &ShellRunArguments {
                background: None,
                leave_running: None,
                env_mode: None,
                command: "set -m; sleep 60 & echo $! > worker.pid; set +m; wait".to_string(),
                cwd: Some(directory.path().to_path_buf()),
                timeout_ms: Some(5_000),
                columns: None,
                rows: None,
                format_commands: None,
            },
            json!({}),
            TerminalRunPaths {
                bcode_runtime: None,
                session_cwd: None,
                artifact_dir: None,
                inputs: None,
                primary_presentation: None,
            },
            &environment,
        );
        assert!(response.output.contains("\"timed_out\":true"));
        let worker: i32 = std::fs::read_to_string(directory.path().join("worker.pid"))
            .expect("the worker started before the timeout")
            .trim()
            .parse()
            .expect("worker pid");
        let deadline = Instant::now() + Duration::from_secs(10);
        // SAFETY: signal 0 only checks that the process exists.
        while unsafe { libc::kill(worker, 0) } == 0 {
            assert!(Instant::now() < deadline, "the worker still runs");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn only_long_foreground_commands_that_can_be_jobs_run_as_jobs() {
        let able = ShellPreparationDescriptor {
            session_id: Some("session".to_owned()),
            artifact_root: Some(PathBuf::from("/artifacts")),
            bcode_runtime: Some(bcode_tool::ToolBcodeRuntimeContext {
                executable: Some(PathBuf::from("/images/bcode")),
                cli_directory: None,
                state_root: PathBuf::from("/state"),
                session_store: None,
                config_file: None,
                session_id: "session".to_owned(),
            }),
            timeout_ms: MAX_FOREGROUND_TIMEOUT_MS + 1,
            ..ShellPreparationDescriptor::default()
        };
        assert!(able.too_long_for_foreground());
        assert!(
            ShellPreparationDescriptor {
                timeout_ms: 60_000,
                ..able.clone()
            }
            .too_long_for_foreground()
        );
        assert!(
            !ShellPreparationDescriptor {
                timeout_ms: MAX_FOREGROUND_TIMEOUT_MS,
                ..able.clone()
            }
            .too_long_for_foreground()
        );
        // Without an executable of Bcode nothing supervises a job.
        let hosted = bcode_tool::ToolBcodeRuntimeContext {
            executable: None,
            ..able.bcode_runtime.clone().expect("runtime")
        };
        assert!(
            !ShellPreparationDescriptor {
                bcode_runtime: Some(hosted),
                ..able.clone()
            }
            .too_long_for_foreground()
        );
        // Without a session's artifacts there is nowhere to keep a job.
        assert!(
            !ShellPreparationDescriptor {
                artifact_root: None,
                ..able
            }
            .too_long_for_foreground()
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancellation_terminates_shell_process_group() {
        let environment = isolated_config_environment("cancellation-process-group");
        let cancellation = bcode_plugin_sdk::ServiceCancellation::default();
        let cancel = cancellation.clone();
        let cancel_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            cancel.cancel();
        });
        let started = Instant::now();
        let response = run_terminal_shell_command_with_environment(
            unobserved(),
            &cancellation,
            bcode_plugin_sdk::TransientProgressLimits::default(),
            "test-cancellation-process-group",
            &ShellRunArguments {
                background: None,
                leave_running: None,
                env_mode: None,
                command: "sh -c 'trap \"\" HUP TERM; sleep 5' | cat".to_string(),
                cwd: None,
                timeout_ms: Some(5_000),
                columns: None,
                rows: None,
                format_commands: None,
            },
            json!({}),
            TerminalRunPaths {
                bcode_runtime: None,
                session_cwd: None,
                artifact_dir: None,
                inputs: None,
                primary_presentation: None,
            },
            &environment,
        );
        cancel_thread.join().expect("cancellation thread");

        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(response.is_error);
        assert!(response.output.contains("\"cancelled\":true"));
        assert!(!response.output.contains("\"timed_out\":true"));
    }
    #[cfg(windows)]
    #[test]
    fn cancellation_terminates_windows_terminal_child_promptly() {
        let environment = isolated_config_environment("windows-cancellation");
        let cancellation = bcode_plugin_sdk::ServiceCancellation::default();
        let cancel = cancellation.clone();
        let cancel_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            cancel.cancel();
        });
        let started = Instant::now();
        let response = run_terminal_shell_command_with_environment(
            unobserved(),
            &cancellation,
            bcode_plugin_sdk::TransientProgressLimits::default(),
            "test-windows-cancellation",
            &ShellRunArguments {
                background: None,
                leave_running: None,
                env_mode: None,
                command: "ping -n 6 127.0.0.1 >NUL".to_string(),
                cwd: None,
                timeout_ms: Some(5_000),
                columns: None,
                rows: None,
                format_commands: None,
            },
            json!({}),
            TerminalRunPaths {
                bcode_runtime: None,
                session_cwd: None,
                artifact_dir: None,
                inputs: None,
                primary_presentation: None,
            },
            &environment,
        );
        cancel_thread.join().expect("cancellation thread");

        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(response.is_error);
        assert!(response.output.contains("\"cancelled\":true"));
        assert!(!response.output.contains("\"timed_out\":true"));
    }

    #[test]
    fn limit_output_bytes_truncates_at_utf8_boundary() {
        let output = limit_output_bytes("abcé".as_bytes(), 4);

        assert_eq!(output.text, "abc");
        assert_eq!(output.original_bytes, 5);
        assert_eq!(output.retained_bytes, 3);
        assert!(output.truncated);
    }

    #[cfg(unix)]
    #[test]
    fn shell_pipeline_preserves_failing_left_side_status() {
        let environment = isolated_config_environment("pipeline");
        let response = run_terminal_shell_command_with_environment(
            unobserved(),
            &bcode_plugin_sdk::ServiceCancellation::default(),
            bcode_plugin_sdk::TransientProgressLimits::default(),
            "test",
            &ShellRunArguments {
                background: None,
                leave_running: None,
                env_mode: None,
                command: "false | sed -n '1,1p'".to_string(),
                cwd: None,
                timeout_ms: Some(1_000),
                columns: None,
                rows: None,
                format_commands: None,
            },
            json!({}),
            TerminalRunPaths {
                bcode_runtime: None,
                session_cwd: None,
                artifact_dir: None,
                inputs: None,
                primary_presentation: None,
            },
            &environment,
        );

        assert!(response.is_error);
        assert!(response.output.contains("\"exit_code\":1"));
    }

    #[test]
    fn typed_input_reaches_the_running_command() {
        let environment = isolated_config_environment("typed-input");
        let artifact_dir = tempfile::tempdir().expect("artifact dir");
        let inputs = send_inputs(
            Duration::from_millis(200),
            [json!({"type": "input", "text": "hello\r"})],
        );
        let response = run_terminal_shell_command_with_environment(
            unobserved(),
            &bcode_plugin_sdk::ServiceCancellation::default(),
            bcode_plugin_sdk::TransientProgressLimits::default(),
            "test-typed-input",
            &ShellRunArguments {
                background: None,
                leave_running: None,
                env_mode: None,
                command: if cfg!(windows) {
                    "powershell -NoLogo -NoProfile -Command $line = Read-Host; Write-Output got:$line"
                        .to_owned()
                } else {
                    "read line; echo \"got:$line\"".to_owned()
                },
                cwd: None,
                timeout_ms: Some(10_000),
                columns: Some(80),
                rows: Some(24),
                format_commands: None,
            },
            json!({}),
            TerminalRunPaths {
                bcode_runtime: None,
                session_cwd: None,
                artifact_dir: Some(artifact_dir.path()),
                inputs: Some(&inputs),
                primary_presentation: None,
            },
            &environment,
        );
        assert!(!response.is_error, "{}", response.output);
        let output: serde_json::Value =
            serde_json::from_str(&response.output).expect("terminal response JSON");
        assert!(
            output["output"].as_str().unwrap().contains("got:hello"),
            "{output}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn long_output_fits_default_model_budget_and_names_readable_full_copy() {
        let environment = isolated_config_environment("long-output-artifact");
        let artifact_dir = tempfile::tempdir().expect("artifact dir");
        let response = run_terminal_shell_command_with_environment(
            unobserved(),
            &bcode_plugin_sdk::ServiceCancellation::default(),
            bcode_plugin_sdk::TransientProgressLimits::default(),
            "test-long-output",
            &ShellRunArguments {
                background: None,
                leave_running: None,
                env_mode: None,
                command: "i=0; while [ $i -lt 3000 ]; do echo \"row $i\"; i=$((i+1)); done"
                    .to_owned(),
                cwd: None,
                timeout_ms: Some(10_000),
                columns: Some(80),
                rows: Some(24),
                format_commands: None,
            },
            json!({}),
            TerminalRunPaths {
                bcode_runtime: None,
                session_cwd: None,
                artifact_dir: Some(artifact_dir.path()),
                inputs: None,
                primary_presentation: None,
            },
            &environment,
        );
        assert!(!response.is_error, "{}", response.output);
        let budget = bcode_config::ToolOutputConfig::default().context_chars;
        assert!(response.output.chars().count() <= budget);
        let output: serde_json::Value = serde_json::from_str(&response.output).unwrap();
        assert_eq!(output["output_truncated"], true);
        let shown = output["output"].as_str().unwrap();
        assert!(shown.starts_with("row 0\nrow 1\n"), "{shown:?}");
        assert!(shown.ends_with("row 2999\n"), "{shown:?}");
        let full = std::fs::read_to_string(output["full_output_path"].as_str().unwrap())
            .expect("full output is readable");
        assert_eq!(output["output_bytes"], full.len());
        // The shown head and tail are verbatim slices of the saved copy around the marker.
        let marker = shown
            .find("[... omitted output bytes ")
            .expect("omission marker");
        let head = &shown[..marker];
        let tail = &shown[shown[marker..].find("...]\n").unwrap() + marker + 5..];
        assert!(full.starts_with(head) && full.ends_with(tail));
        assert_eq!(output["retained_output_bytes"], head.len() + tail.len());
    }

    #[test]
    fn malformed_input_ends_the_command_with_its_reason() {
        let too_long = "x".repeat(crate::contracts::MAX_SHELL_INPUT_BYTES + 1);
        let mut foreign = shell_input(json!({}));
        foreign.schema = "other".to_owned();
        for (input, reason) in [
            (
                Ok(shell_input(
                    json!({"type": "resize", "columns": 0, "rows": 4}),
                )),
                "terminal resize dimensions must be positive",
            ),
            (
                Ok(shell_input(json!({"type": "input", "text": too_long}))),
                "typed shell input is too large",
            ),
            (Ok(foreign), "unsupported shell invocation input schema"),
            (
                Err("shell input routing failed (gone): no route".to_owned()),
                "shell input routing failed (gone): no route",
            ),
        ] {
            let (sender, inputs) = tokio::sync::mpsc::channel(1);
            sender.try_send(input).expect("queued");
            let started = Instant::now();
            let response = run_terminal_shell_command_with_environment(
                unobserved(),
                &bcode_plugin_sdk::ServiceCancellation::default(),
                bcode_plugin_sdk::TransientProgressLimits::default(),
                "test-malformed-input",
                &ShellRunArguments {
                    background: None,
                    leave_running: None,
                    env_mode: None,
                    command: if cfg!(windows) {
                        "powershell -NoLogo -NoProfile -Command Read-Host".to_owned()
                    } else {
                        "read line".to_owned()
                    },
                    cwd: None,
                    timeout_ms: Some(60_000),
                    columns: Some(80),
                    rows: Some(24),
                    format_commands: None,
                },
                json!({}),
                TerminalRunPaths {
                    bcode_runtime: None,
                    session_cwd: None,
                    artifact_dir: None,
                    inputs: Some(&StdMutex::new(inputs)),
                    primary_presentation: None,
                },
                &isolated_config_environment("malformed-input"),
            );
            assert!(response.is_error);
            assert_eq!(response.output, reason);
            assert!(started.elapsed() < Duration::from_secs(50));
        }
    }

    #[cfg(unix)]
    #[test]
    fn active_terminal_control_resize_reaches_pty_and_recording() {
        let environment = isolated_config_environment("active-resize-recording");
        let artifact_dir = tempfile::tempdir().expect("artifact dir");
        // Repeated sizes are applied once.
        let inputs = send_inputs(
            Duration::from_millis(40),
            [(100, 30), (100, 30), (132, 40), (132, 40)]
                .map(|(columns, rows)| json!({"type":"resize","columns":columns,"rows":rows})),
        );
        let response = run_terminal_shell_command_with_environment(
            unobserved(),
            &bcode_plugin_sdk::ServiceCancellation::default(),
            bcode_plugin_sdk::TransientProgressLimits::default(),
            "test-active-resize",
            &ShellRunArguments {
                background: None,
                leave_running: None,
                env_mode: None,
                command: "sleep 0.15; printf 'resized\\n'".to_owned(),
                cwd: None,
                timeout_ms: Some(5_000),
                columns: Some(80),
                rows: Some(24),
                format_commands: None,
            },
            json!({}),
            TerminalRunPaths {
                bcode_runtime: None,
                session_cwd: None,
                artifact_dir: Some(artifact_dir.path()),
                inputs: Some(&inputs),
                primary_presentation: None,
            },
            &environment,
        );
        assert!(!response.is_error, "{}", response.output);
        let Some(ToolInvocationResult::Artifact { artifact }) = response.result else {
            panic!("expected artifact");
        };
        let recording = artifact
            .refs
            .iter()
            .find(|reference| reference.key == SHELL_RECORDING_REF_KEY)
            .expect("recording reference");
        let path = url::Url::parse(recording.storage_uri.as_deref().expect("recording URI"))
            .expect("recording URL")
            .to_file_path()
            .expect("recording path");
        let (_, frames) = recording::read_recording(&path).expect("valid recording");
        let recorded_resizes = frames
            .iter()
            .filter_map(|frame| match frame {
                recording::ShellRecordingFrame::Resize { columns, rows, .. } => {
                    Some((*columns, *rows))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(recorded_resizes, vec![(100, 30), (132, 40)]);
        let final_output: serde_json::Value =
            serde_json::from_str(&response.output).expect("terminal response JSON");
        assert_eq!(final_output["columns"], 132);
        assert_eq!(final_output["rows"], 40);
    }

    #[cfg(unix)]
    #[test]
    fn a_shell_result_states_the_lines_of_its_whole_output() {
        let environment = isolated_config_environment("output-lines");
        for (command, lines) in [("seq 3000", 3000), ("printf 'one'", 1), ("true", 0)] {
            let response = run_terminal_shell_command_with_environment(
                unobserved(),
                &bcode_plugin_sdk::ServiceCancellation::default(),
                bcode_plugin_sdk::TransientProgressLimits::default(),
                "test-output-lines",
                &ShellRunArguments {
                    background: None,
                    leave_running: None,
                    env_mode: None,
                    command: command.to_owned(),
                    cwd: None,
                    timeout_ms: Some(60_000),
                    columns: Some(80),
                    rows: Some(24),
                    format_commands: None,
                },
                json!({}),
                TerminalRunPaths {
                    bcode_runtime: None,
                    session_cwd: None,
                    artifact_dir: None,
                    inputs: None,
                    primary_presentation: None,
                },
                &environment,
            );
            let Some(ToolInvocationResult::Artifact { artifact }) = response.result else {
                panic!("expected shell artifact");
            };
            assert_eq!(
                artifact.metadata[TOOL_ARTIFACT_OUTPUT_LINES_KEY], lines,
                "{command}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn large_terminal_recording_keeps_semantic_response_bounded() {
        const COMPLETE_BYTES: u64 = 128 * 1024;
        let environment = isolated_config_environment("bounded-large-terminal");
        let artifact_dir = tempfile::tempdir().expect("artifact dir");
        let response = run_terminal_shell_command_with_environment(
            unobserved(),
            &bcode_plugin_sdk::ServiceCancellation::default(),
            bcode_plugin_sdk::TransientProgressLimits::default(),
            "test-bounded-large-terminal",
            &ShellRunArguments {
                background: None,
                leave_running: None,
                env_mode: None,
                command: "head -c 131072 /dev/zero | tr '\\0' x".to_owned(),
                cwd: None,
                timeout_ms: Some(60_000),
                columns: Some(80),
                rows: Some(24),
                format_commands: None,
            },
            json!({}),
            TerminalRunPaths {
                bcode_runtime: None,
                session_cwd: None,
                artifact_dir: Some(artifact_dir.path()),
                inputs: None,
                primary_presentation: None,
            },
            &environment,
        );
        assert!(!response.is_error, "large terminal command failed");
        assert!(response.output.len() <= MAX_INLINE_TERMINAL_OUTPUT_BYTES + 1_024);
        assert!(
            response
                .full_output
                .as_ref()
                .is_some_and(|output| output.len() <= MAX_INLINE_TERMINAL_OUTPUT_BYTES + 1_024)
        );
        let Some(ToolInvocationResult::Artifact { artifact }) = response.result else {
            panic!("expected shell artifact");
        };
        let recording = artifact
            .refs
            .iter()
            .find(|reference| reference.key == SHELL_RECORDING_REF_KEY)
            .expect("recording reference");
        assert_eq!(
            recording
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("output_bytes"))
                .and_then(serde_json::Value::as_u64),
            Some(COMPLETE_BYTES)
        );
        let path = url::Url::parse(recording.storage_uri.as_deref().expect("recording URI"))
            .expect("recording URL")
            .to_file_path()
            .expect("recording path");
        let (summary, _) = recording::read_recording(&path).expect("valid recording");
        assert_eq!(summary.output_bytes, COMPLETE_BYTES);
    }

    #[cfg(unix)]
    #[test]
    #[allow(clippy::too_many_lines)] // One invocation verifies the full recording artifact lifecycle.
    fn terminal_invocation_publishes_one_valid_authoritative_recording() {
        let environment = isolated_config_environment("recording-integration");
        let artifact_dir = tempfile::tempdir().expect("artifact dir");
        let (emitter, events) = bcode_plugin_sdk::tool_events::recording();
        let response = run_terminal_shell_command_with_environment(
            emitter,
            &bcode_plugin_sdk::ServiceCancellation::default(),
            bcode_plugin_sdk::TransientProgressLimits::default(),
            "test-recording",
            &ShellRunArguments {
                background: None,
                leave_running: None,
                env_mode: None,
                command: "printf 'recorded output\\n'".to_owned(),
                cwd: None,
                timeout_ms: Some(5_000),
                columns: Some(80),
                rows: Some(24),
                format_commands: None,
            },
            json!({}),
            TerminalRunPaths {
                bcode_runtime: None,
                session_cwd: None,
                artifact_dir: Some(artifact_dir.path()),
                inputs: None,
                primary_presentation: None,
            },
            &environment,
        );
        assert!(!response.is_error, "{}", response.output);
        let Some(ToolInvocationResult::Artifact { artifact }) = &response.result else {
            panic!("expected artifact");
        };
        let recordings = artifact
            .refs
            .iter()
            .filter(|reference| reference.key == SHELL_RECORDING_REF_KEY)
            .collect::<Vec<_>>();
        assert_eq!(recordings.len(), 1);
        assert_eq!(
            recordings[0].content_type.as_deref(),
            Some(SHELL_RECORDING_CONTENT_TYPE)
        );
        assert_eq!(
            recordings[0]
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("format_version"))
                .and_then(serde_json::Value::as_u64),
            Some(3)
        );
        let uri = recordings[0].storage_uri.as_deref().expect("recording URI");
        let path = url::Url::parse(uri)
            .expect("recording URL")
            .to_file_path()
            .expect("recording path");
        let (summary, frames) = recording::read_recording(&path).expect("valid recording");
        assert_eq!(summary.columns, 80);
        assert_eq!(summary.rows, 24);
        assert!(summary.output_bytes >= 16);
        assert!(frames.iter().any(|frame| matches!(
            frame,
            recording::ShellRecordingFrame::Finish {
                exit_code: Some(0),
                timed_out: false,
                cancelled: false,
                ..
            }
        )));
        assert!(!path.with_extension("shell-recording.partial").exists());
        let artifact_updates = events
            .presentations()
            .into_iter()
            .filter_map(|update| update.artifact)
            .map(|artifact| {
                (
                    artifact.committed_bytes,
                    artifact.revision,
                    artifact.finalized,
                    artifact.storage_uri,
                )
            })
            .collect::<Vec<_>>();
        assert_ne!(
            artifact_updates,
            [] as [(u64, u64, bool, std::string::String); 0]
        );
        // A semantic-only refresh re-attaches the current checkpoint unchanged, so an update
        // either repeats the previous checkpoint exactly or advances its revision without
        // shrinking the committed prefix. The host ignores the repeated checkpoint.
        assert!(
            artifact_updates.windows(2).all(|window| {
                window[1] == window[0]
                    || (!window[0].2 && window[1].0 >= window[0].0 && window[1].1 > window[0].1)
            }),
            "artifact checkpoints must repeat or advance: {artifact_updates:?}"
        );
        assert!(artifact_updates.last().expect("final update").2);
        assert_eq!(
            url::Url::parse(&artifact_updates.last().expect("final update").3)
                .expect("final update URL")
                .to_file_path()
                .expect("final update path"),
            path
        );
    }

    #[cfg(unix)]
    #[test]
    #[allow(clippy::too_many_lines)] // One lifecycle matrix shares the full invocation/reopen path.
    fn terminal_recordings_preserve_timeout_cancellation_and_nonzero_status() {
        // Recordings keep the platform's strsignal spelling.
        let signal_name = terminal_process::signal_name;
        let terminated = signal_name(libc::SIGTERM);
        let killed = signal_name(libc::SIGKILL);
        let environment = isolated_config_environment("recording-terminal-status");
        for (
            name,
            command,
            timeout_ms,
            cancel,
            expected_exit,
            expected_signal,
            timed_out,
            cancelled,
        ) in [
            (
                "nonzero",
                "exit 7",
                5_000,
                false,
                Some(7),
                None,
                false,
                false,
            ),
            (
                "signal",
                "kill -TERM $$",
                5_000,
                false,
                Some(1),
                Some(terminated.as_str()),
                false,
                false,
            ),
            (
                "timeout",
                "sleep 10",
                0,
                false,
                Some(1),
                Some(killed.as_str()),
                true,
                false,
            ),
            (
                "cancel",
                "sleep 10",
                5_000,
                true,
                Some(1),
                Some(killed.as_str()),
                false,
                true,
            ),
        ] {
            let artifact_dir = tempfile::tempdir().expect("artifact dir");
            let cancellation = bcode_plugin_sdk::ServiceCancellation::default();
            if cancel {
                cancellation.cancel();
            }
            let response = run_terminal_shell_command_with_environment(
                unobserved(),
                &cancellation,
                bcode_plugin_sdk::TransientProgressLimits::default(),
                name,
                &ShellRunArguments {
                    background: None,
                    leave_running: None,
                    env_mode: None,
                    command: command.to_owned(),
                    cwd: None,
                    timeout_ms: Some(timeout_ms),
                    columns: Some(80),
                    rows: Some(24),
                    format_commands: None,
                },
                json!({}),
                TerminalRunPaths {
                    bcode_runtime: None,
                    session_cwd: None,
                    artifact_dir: Some(artifact_dir.path()),
                    inputs: None,
                    primary_presentation: None,
                },
                &environment,
            );
            let Some(ToolInvocationResult::Artifact { artifact }) = response.result else {
                panic!("{name}: expected artifact: {}", response.output);
            };
            let recording = artifact
                .refs
                .iter()
                .find(|reference| reference.key == SHELL_RECORDING_REF_KEY)
                .expect("recording reference");
            let path = url::Url::parse(
                recording
                    .storage_uri
                    .as_deref()
                    .expect("recording storage URI"),
            )
            .expect("recording URL")
            .to_file_path()
            .expect("recording path");
            let (_, frames) = recording::read_recording(&path).expect("valid recording");
            assert!(
                frames.iter().any(|frame| matches!(
                    frame,
                    recording::ShellRecordingFrame::Finish {
                        exit_code,
                        signal,
                        timed_out: actual_timed_out,
                        cancelled: actual_cancelled,
                        ..
                    } if *exit_code == expected_exit
                        && signal.as_deref() == expected_signal
                        && *actual_timed_out == timed_out
                        && *actual_cancelled == cancelled
                )),
                "{name}: {frames:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn terminal_mode_returns_semantic_terminal_result() {
        let environment = isolated_config_environment("terminal");
        let response = run_terminal_shell_command_with_environment(
            unobserved(),
            &bcode_plugin_sdk::ServiceCancellation::default(),
            bcode_plugin_sdk::TransientProgressLimits::default(),
            "test-terminal-semantic",
            &ShellRunArguments {
                background: None,
                leave_running: None,
                env_mode: None,
                command: "printf 'semantic terminal\\n'".to_string(),
                cwd: None,
                timeout_ms: Some(5_000),
                columns: Some(80),
                rows: Some(24),
                format_commands: None,
            },
            json!({}),
            TerminalRunPaths {
                bcode_runtime: None,
                session_cwd: None,
                artifact_dir: None,
                inputs: None,
                primary_presentation: None,
            },
            &environment,
        );

        assert!(!response.is_error, "{}", response.output);
        let ShellRunResult::Terminal {
            exit_code,
            timed_out,
            cancelled,
            output_tail,
            columns,
            rows,
            ..
        } = shell_result_from_artifact(&response).expect("expected shell artifact")
        else {
            panic!("expected semantic terminal shell result");
        };
        assert_eq!(exit_code, Some(0));
        assert!(!timed_out);
        assert!(!cancelled);
        assert!(output_tail.contains("semantic terminal"));
        assert_eq!(columns, 80);
        assert_eq!(rows, 24);
    }

    #[cfg(windows)]
    #[test]
    fn terminal_mode_executes_cmd_through_native_pty() {
        let environment = isolated_config_environment("windows-terminal");
        let response = run_terminal_shell_command_with_environment(
            unobserved(),
            &bcode_plugin_sdk::ServiceCancellation::default(),
            bcode_plugin_sdk::TransientProgressLimits::default(),
            "test-windows-terminal-semantic",
            &ShellRunArguments {
                background: None,
                leave_running: None,
                env_mode: None,
                command: "echo semantic windows terminal".to_string(),
                cwd: None,
                timeout_ms: Some(5_000),
                columns: Some(80),
                rows: Some(24),
                format_commands: None,
            },
            json!({}),
            TerminalRunPaths {
                bcode_runtime: None,
                session_cwd: None,
                artifact_dir: None,
                inputs: None,
                primary_presentation: None,
            },
            &environment,
        );

        assert!(!response.is_error, "{}", response.output);
        let ShellRunResult::Terminal {
            exit_code,
            timed_out,
            cancelled,
            output_tail,
            ..
        } = shell_result_from_artifact(&response).expect("expected shell artifact")
        else {
            panic!("expected semantic terminal shell result");
        };
        assert_eq!(exit_code, Some(0));
        assert!(!timed_out);
        assert!(!cancelled);
        assert!(output_tail.contains("semantic windows terminal"));
    }

    #[cfg(unix)]
    #[test]
    fn terminal_mode_preserves_ansi_output() {
        let response = run_terminal_shell_command(
            unobserved(),
            &bcode_plugin_sdk::ServiceCancellation::default(),
            bcode_plugin_sdk::TransientProgressLimits::default(),
            "test-terminal-ansi",
            &ShellRunArguments {
                background: None,
                leave_running: None,
                env_mode: None,
                command: "printf '\\033[31mred\\033[0m\\n'".to_string(),
                cwd: None,
                timeout_ms: Some(5_000),
                columns: Some(80),
                rows: Some(24),
                format_commands: None,
            },
            json!({}),
            TerminalRunPaths {
                bcode_runtime: None,
                session_cwd: None,
                artifact_dir: None,
                inputs: None,
                primary_presentation: None,
            },
        );

        assert!(!response.is_error, "{}", response.output);
        let ShellRunResult::Terminal { output_tail, .. } =
            shell_result_from_artifact(&response).expect("expected shell artifact")
        else {
            panic!("expected semantic terminal shell result");
        };
        assert!(output_tail.contains("\u{1b}[31mred\u{1b}[0m"));
    }

    const TEST_SUCCESS: TerminalShellStatus = TerminalShellStatus {
        exit_code: 0,
        signal: None,
        success: true,
        timed_out: false,
        cancelled: false,
    };

    fn test_encoding<'a>(
        command: &'a str,
        output: &'a LimitedOutput,
        model_context_chars: usize,
    ) -> TerminalOutputEncoding<'a> {
        TerminalOutputEncoding {
            command,
            cwd: None,
            status: &TEST_SUCCESS,
            output,
            output_head: None,
            columns: 80,
            rows: 24,
            environment_notice: None,
            full_output_path: None,
            model_context_chars,
        }
    }

    fn complete_output(text: String) -> LimitedOutput {
        LimitedOutput {
            original_bytes: text.len(),
            retained_bytes: text.len(),
            truncated: false,
            text,
        }
    }

    #[test]
    fn model_output_fits_context_budget_and_reports_truthful_truncation() {
        // Escapes and multi-byte text make JSON characters differ from output bytes.
        let text = (0..400).fold(String::new(), |mut text, line| {
            use std::fmt::Write as _;
            let _ = writeln!(text, "line {line:03} \"quoted\"\t\u{1b}[0m é");
            text
        });
        let output = complete_output(text.clone());
        let artifact = Path::new("/artifacts/tool-output-call-clean.txt");
        for budget in [1_000, 1_500, 4_000] {
            let (encoded, full, visible) = encode_terminal_output(&TerminalOutputEncoding {
                full_output_path: Some(artifact),
                ..test_encoding("cat big.log", &output, budget)
            })
            .unwrap();
            assert!(
                encoded.chars().count() <= budget,
                "{budget}: {}",
                encoded.chars().count()
            );
            let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
            let shown = value["output"].as_str().unwrap();
            assert_eq!(shown, visible.text);
            assert_head_and_tail_shown(&text, shown, &visible);
            assert_eq!(value["output_truncated"], true);
            assert_eq!(
                value["retained_output_bytes"],
                visible.head_bytes + visible.tail_bytes
            );
            assert_eq!(value["output_bytes"], text.len());
            assert_eq!(value["full_output_path"], artifact.display().to_string());
            assert!(
                value["output_notice"]
                    .as_str()
                    .unwrap()
                    .contains("full_output_path")
            );
            // The full encoding keeps everything for traces.
            let full: serde_json::Value = serde_json::from_str(&full).unwrap();
            assert_eq!(full["output"], text);
            assert_eq!(full["output_truncated"], false);
        }
    }

    /// `shown` is the verbatim beginning and end of `full`, with a marker naming exactly the
    /// omitted byte range between them.
    fn assert_head_and_tail_shown(full: &str, shown: &str, visible: &ModelOutputView) {
        let omitted = visible.omitted();
        assert!(!omitted.is_empty());
        assert!(visible.head_bytes > 0, "the beginning is shown");
        assert!(visible.tail_bytes > 0, "the end is shown");
        assert!(shown.starts_with(&full[..omitted.start]));
        assert!(shown.ends_with(&full[omitted.end..]));
        assert!(shown.contains(&format!(
            "omitted output bytes {}-{} of {}",
            omitted.start,
            omitted.end,
            full.len()
        )));
    }

    #[test]
    fn long_output_keeps_requested_leading_lines_and_final_lines() {
        let text = (1..=200).fold(String::new(), |mut text, line| {
            use std::fmt::Write as _;
            let _ = writeln!(text, "line {line:03}: build step output");
            text
        });
        let output = complete_output(text.clone());
        let artifact = Path::new("/artifacts/clean.txt");
        let (encoded, _, visible) = encode_terminal_output(&TerminalOutputEncoding {
            full_output_path: Some(artifact),
            ..test_encoding("make 2>&1", &output, 3_000)
        })
        .unwrap();
        let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        let shown = value["output"].as_str().unwrap();
        assert!(shown.starts_with("line 001: build step output\nline 002:"));
        assert!(shown.ends_with("line 200: build step output\n"));
        assert_head_and_tail_shown(&text, shown, &visible);
        let omitted = visible.omitted();
        // The notice gives the exact artifact.read arguments for the gap.
        assert!(value["output_notice"].as_str().unwrap().contains(&format!(
            "offset_bytes={}, max_bytes={}",
            omitted.start,
            omitted.len()
        )));
    }

    #[test]
    fn output_longer_than_the_retained_tail_shows_the_captured_head() {
        let full = (1..=3_000).fold(String::new(), |mut text, line| {
            use std::fmt::Write as _;
            let _ = writeln!(text, "row {line:04}");
            text
        });
        let tail_start = full.len() - MAX_INLINE_TERMINAL_OUTPUT_BYTES;
        let output = LimitedOutput {
            text: full[tail_start..].to_owned(),
            original_bytes: full.len(),
            retained_bytes: MAX_INLINE_TERMINAL_OUTPUT_BYTES,
            truncated: true,
        };
        let head = &full[..MAX_INLINE_TERMINAL_OUTPUT_BYTES];
        let (encoded, full_encoded, visible) = encode_terminal_output(&TerminalOutputEncoding {
            output_head: Some(head),
            full_output_path: Some(Path::new("/artifacts/clean.txt")),
            ..test_encoding("seq", &output, 16_000)
        })
        .unwrap();
        assert!(encoded.chars().count() <= 16_000);
        let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        let shown = value["output"].as_str().unwrap();
        assert!(shown.starts_with("row 0001\nrow 0002\n"));
        assert!(shown.ends_with("row 3000\n"));
        assert_head_and_tail_shown(&full, shown, &visible);
        // Traces keep a bounded head and tail of the captured output, like the model copy but
        // without the model budget.
        let traced: serde_json::Value = serde_json::from_str(&full_encoded).unwrap();
        let traced = traced["output"].as_str().unwrap();
        assert!(traced.starts_with("row 0001\n"));
        assert!(traced.ends_with("row 3000\n"));
        assert!(traced.len() > shown.len());
        assert!(traced.len() <= MAX_INLINE_TERMINAL_OUTPUT_BYTES + 256);
    }

    #[cfg(unix)]
    #[test]
    fn host_delivered_shell_config_keeps_the_configured_model_budget() {
        let environment = isolated_config_environment("explicit-budget");
        let user_config = PathBuf::from(
            bcode_config::ConfigEnvironment::var(&environment, "XDG_CONFIG_HOME").unwrap(),
        )
        .join("bcode");
        std::fs::create_dir_all(&user_config).unwrap();
        std::fs::write(
            user_config.join(bcode_config::DEFAULT_CONFIG_FILE_NAME),
            "[model.tool_output]\ncontext_chars = 1500\n",
        )
        .unwrap();
        let explicit = ShellToolConfig {
            env: bcode_config::ShellToolEnvConfig {
                mode: bcode_config::ShellToolEnvMode::Inherit,
                ..bcode_config::ShellToolEnvConfig::default()
            },
            ..ShellToolConfig::default()
        };
        let response = run_terminal_shell_command_inner(
            unobserved(),
            &bcode_plugin_sdk::ServiceCancellation::default(),
            bcode_plugin_sdk::TransientProgressLimits::default(),
            "test-explicit-budget",
            &ShellRunArguments {
                background: None,
                leave_running: None,
                env_mode: None,
                command: "seq 1 3000".to_string(),
                cwd: None,
                timeout_ms: Some(10_000),
                columns: Some(80),
                rows: Some(24),
                format_commands: None,
            },
            json!({}),
            TerminalRunPaths {
                bcode_runtime: None,
                session_cwd: None,
                artifact_dir: None,
                inputs: None,
                primary_presentation: None,
            },
            &environment,
            Some(&explicit),
            &crate::wait_clock::WaitClock::default(),
            std::ffi::OsStr::new("direnv"),
        )
        .unwrap();
        assert!(!response.is_error, "{}", response.output);
        assert!(
            response.output.chars().count() <= 1_500,
            "{}",
            response.output
        );
        let value: serde_json::Value = serde_json::from_str(&response.output).unwrap();
        let shown = value["output"].as_str().unwrap();
        assert!(shown.starts_with("1\n2\n3\n"), "{shown}");
        assert!(shown.ends_with("2999\n3000\n"), "{shown}");
    }

    #[test]
    fn complete_output_within_budget_is_not_marked_truncated() {
        let output = complete_output("short\n".to_owned());
        let (encoded, _, _) = encode_terminal_output(&TerminalOutputEncoding {
            full_output_path: Some(Path::new("/artifacts/clean.txt")),
            ..test_encoding("echo short", &output, 4_000)
        })
        .unwrap();
        let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(value["output"], "short\n");
        assert_eq!(value["output_truncated"], false);
        assert_eq!(value["retained_output_bytes"], value["output_bytes"]);
        assert!(value.get("output_notice").is_none());
    }

    #[test]
    fn truncated_output_without_saved_copy_says_so() {
        let output = complete_output("x".repeat(10_000));
        let (encoded, _, _) =
            encode_terminal_output(&test_encoding("yes x", &output, 1_000)).unwrap();
        let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(value["output_truncated"], true);
        assert!(value.get("full_output_path").is_none());
        assert!(
            value["output_notice"]
                .as_str()
                .unwrap()
                .contains("no complete copy")
        );
    }

    #[test]
    fn long_commands_are_echoed_as_marked_previews() {
        let command = format!("cat <<'EOF'\n{}\nEOF", "body ".repeat(500));
        let output = complete_output("ok\n".to_owned());
        let (encoded, full, _) =
            encode_terminal_output(&test_encoding(&command, &output, 4_000)).unwrap();
        let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        let echoed = value["command"].as_str().unwrap();
        assert!(echoed.chars().count() <= MAX_MODEL_COMMAND_ECHO_CHARS + 1);
        assert!(command.starts_with(echoed.trim_end_matches('…')));
        assert_eq!(value["command_total_chars"], command.chars().count());
        assert_eq!(value["output"], "ok\n");
        let full: serde_json::Value = serde_json::from_str(&full).unwrap();
        assert_eq!(full["command"], command);
        let short = encode_terminal_output(&test_encoding("ls", &output, 4_000))
            .unwrap()
            .0;
        let short: serde_json::Value = serde_json::from_str(&short).unwrap();
        assert_eq!(short["command"], "ls");
        assert!(short.get("command_total_chars").is_none());
    }

    #[test]
    fn terminal_output_encoding_returns_inline_tail() {
        let output = LimitedOutput {
            text: "hello".to_string(),
            original_bytes: 5,
            retained_bytes: 5,
            truncated: false,
        };
        let (_encoded, full_encoded, inline_output) =
            encode_terminal_output(&test_encoding("printf hello", &output, 4_000))
                .expect("terminal output encodes");

        assert_eq!(inline_output.text, "hello");
        assert_eq!(inline_output.original_bytes, 5);
        assert_eq!(inline_output.head_bytes + inline_output.tail_bytes, 5);
        assert!(inline_output.omitted().is_empty());
        assert!(full_encoded.contains("hello"));
    }

    #[test]
    fn terminal_result_tail_marks_truncation_and_byte_counts() {
        let output = LimitedOutput {
            text: format!("{}tail", "x".repeat(MAX_INLINE_TERMINAL_OUTPUT_BYTES + 128)),
            original_bytes: MAX_INLINE_TERMINAL_OUTPUT_BYTES + 132,
            retained_bytes: MAX_INLINE_TERMINAL_OUTPUT_BYTES + 132,
            truncated: false,
        };

        let limited = limit_terminal_inline_output(&output);

        assert!(limited.truncated);
        assert_eq!(limited.original_bytes, output.original_bytes);
        assert!(limited.retained_bytes <= MAX_INLINE_TERMINAL_OUTPUT_BYTES);
        assert!(limited.text.ends_with("tail"));
    }

    #[test]
    fn terminal_final_output_is_smaller_tail() {
        let output = LimitedOutput {
            text: format!("{}tail", "x".repeat(MAX_INLINE_TERMINAL_OUTPUT_BYTES + 128)),
            original_bytes: MAX_INLINE_TERMINAL_OUTPUT_BYTES + 132,
            retained_bytes: MAX_INLINE_TERMINAL_OUTPUT_BYTES + 132,
            truncated: false,
        };

        let limited = limit_terminal_inline_output(&output);

        assert!(limited.truncated);
        assert!(limited.retained_bytes <= MAX_INLINE_TERMINAL_OUTPUT_BYTES);
        assert!(limited.text.ends_with("tail"));
    }

    #[test]
    fn prelude_gate_suppresses_until_marker() {
        let mut filter = PreludeGate::new(vec!["__MARK__".to_string()]);

        assert_eq!(filter.write(b"direnv: loading\n"), [] as [u8; 0]);
        assert_eq!(filter.write(b"__MARK__\nhello\n"), b"hello\n");
        assert_eq!(filter.write(b"world\n"), b"world\n");
        assert_eq!(filter.finish(), [] as [u8; 0]);
    }

    #[test]
    fn prelude_gate_handles_split_marker() {
        let mut filter = PreludeGate::new(vec!["__MARK__".to_string()]);

        assert_eq!(filter.write(b"noise\n__MA"), [] as [u8; 0]);
        assert_eq!(filter.write(b"RK__\r\noutput"), b"output");
    }

    #[test]
    fn prelude_gate_preserves_output_without_marker() {
        let mut filter = PreludeGate::new(vec!["__MARK__".to_string()]);

        assert_eq!(filter.write(b"direnv error\n"), [] as [u8; 0]);
        assert_eq!(filter.finish(), b"direnv error\n");
    }

    #[test]
    fn prelude_gate_passes_through_when_disabled() {
        let mut filter = PreludeGate::new(Vec::new());

        assert_eq!(filter.write(b"hello"), b"hello");
        assert_eq!(filter.finish(), [] as [u8; 0]);
    }

    #[test]
    fn prelude_gate_uses_earliest_generic_marker() {
        let mut filter = PreludeGate::new(vec!["__SECOND__".to_string(), "__FIRST__".to_string()]);

        assert_eq!(
            filter.write(b"noise\n__FIRST__\noutput\n__SECOND__\n"),
            b"output\n__SECOND__\n"
        );
    }

    #[test]
    fn output_config_builds_enabled_prelude_markers() {
        let markers = prelude_markers_from_output_config(&ShellToolOutputConfig {
            prelude_gates: vec![
                bcode_config::ShellToolPreludeGateConfig {
                    name: "enabled".to_string(),
                    marker: "__READY__".to_string(),
                    enabled: true,
                    ..bcode_config::ShellToolPreludeGateConfig::default()
                },
                bcode_config::ShellToolPreludeGateConfig {
                    name: "disabled".to_string(),
                    marker: "__IGNORED__".to_string(),
                    enabled: false,
                    ..bcode_config::ShellToolPreludeGateConfig::default()
                },
            ],
            ..ShellToolOutputConfig::default()
        });

        assert_eq!(markers.live, vec!["__READY__".to_string()]);
        assert_eq!(markers.replay, vec!["__READY__".to_string()]);
        assert_eq!(markers.clean, vec!["__READY__".to_string()]);
    }

    #[test]
    #[ignore = "manual release benchmark"]
    fn benchmark_live_stream_recording_overhead() {
        const BYTES: usize = 4 * 1024 * 1024;
        const ROUNDS: usize = 9;
        let input = vec![b'x'; BYTES];
        let context = ShellVisualStreamContext {
            columns: 120,
            rows: 30,
            timeout_ms: DEFAULT_SHELL_TIMEOUT_MS,
            arguments: serde_json::Value::Null,
            primary_presentation: None,
            prelude_markers: PreludeGateMarkers::default(),
            progress_limits: bcode_plugin_sdk::TransientProgressLimits::default(),
            cancellation: bcode_plugin_sdk::ServiceCancellation::default(),
        };
        let mut baseline = Vec::with_capacity(ROUNDS);
        let mut recorded = Vec::with_capacity(ROUNDS);
        let dir = tempfile::tempdir().expect("temp dir");
        for round in 0..ROUNDS {
            let measure = |recording: Option<PathBuf>| {
                let started = Instant::now();
                let mut output = read_limited_streaming(
                    std::io::Cursor::new(&input),
                    &unobserved(),
                    "benchmark-call",
                    &context,
                    TerminalStreamPaths {
                        semantic: None,
                        clean: None,
                        raw: None,
                        replay: None,
                        recording,
                        recording_ready: None,
                        budget: None,
                        commits: None,
                    },
                )
                .expect("stream benchmark");
                let elapsed = started.elapsed().as_nanos();
                if let Some(writer) = output.recording_writer.take() {
                    writer
                        .finish(1, Some(0), None, false, false)
                        .expect("recording finalization");
                }
                elapsed
            };
            let recording = Some(dir.path().join(format!("recording-{round}.bcsr")));
            if round % 2 == 0 {
                baseline.push(measure(None));
                recorded.push(measure(recording));
            } else {
                recorded.push(measure(recording));
                baseline.push(measure(None));
            }
        }
        baseline.sort_unstable();
        recorded.sort_unstable();
        let baseline = baseline[ROUNDS / 2];
        let recorded = recorded[ROUNDS / 2];
        let overhead = recorded.saturating_sub(baseline).saturating_mul(10_000) / baseline;
        eprintln!(
            "shell live stream benchmark ({ROUNDS} median rounds x {BYTES} bytes): baseline={} ns/byte, recorded={} ns/byte, overhead={}.{:02}%",
            baseline / BYTES as u128,
            recorded / BYTES as u128,
            overhead / 100,
            overhead % 100,
        );
    }

    // Linux retains the PTY master until inherited slave handles close. macOS
    // instead reports EOF when the controlling session leader exits.
    #[cfg(target_os = "linux")]
    #[test]
    fn terminal_capture_deadline_covers_inherited_stdin() {
        let environment = isolated_config_environment("inherited-stdin");
        let dir = tempfile::tempdir().expect("artifacts");
        let started = Instant::now();
        let response = run_terminal_shell_command_with_environment(
            unobserved(),
            &bcode_plugin_sdk::ServiceCancellation::default(),
            bcode_plugin_sdk::TransientProgressLimits::default(),
            "inherited-stdin",
            &ShellRunArguments {
                background: None,
                leave_running: None,
            env_mode: None,
                // Like the validation launcher: new session, redirected output, inherited stdin.
                // The descendant exits on its own so this test never leaks a long-lived process.
                command: "python3 -c 'import subprocess; subprocess.Popen([\"sleep\", \"2\"], start_new_session=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL); print(\"launched\")'".to_owned(),
                cwd: None,
                timeout_ms: Some(200),
                columns: Some(80),
                rows: Some(24),
                format_commands: None,
            },
            json!({}),
            TerminalRunPaths {
                bcode_runtime: None,
                session_cwd: None,
                artifact_dir: Some(dir.path()),
                inputs: None,
                primary_presentation: None,
            },
            &environment,
        );
        assert!(
            response.is_error,
            "incomplete capture must not report success: {}",
            response.output
        );
        assert!(response.output.contains("timed out"), "{}", response.output);
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(
            response.result.is_none(),
            "no complete replay for unfinished capture"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn terminal_capture_cancellation_interrupts_inherited_stdin() {
        let environment = isolated_config_environment("cancel-inherited-stdin");
        let dir = tempfile::tempdir().expect("artifacts");
        let cancellation = bcode_plugin_sdk::ServiceCancellation::default();
        let cancel = cancellation.clone();
        let watcher = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            cancel.cancel();
        });
        let started = Instant::now();
        let response = run_terminal_shell_command_with_environment(
            unobserved(),
            &cancellation,
            bcode_plugin_sdk::TransientProgressLimits::default(),
            "cancel-inherited-stdin",
            &ShellRunArguments {
                background: None,
                leave_running: None,
            env_mode: None,
                command: "python3 -c 'import subprocess; subprocess.Popen([\"sleep\", \"2\"], start_new_session=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)'".to_owned(),
                cwd: None,
                timeout_ms: Some(10_000),
                columns: Some(80),
                rows: Some(24),
                format_commands: None,
            },
            json!({}),
            TerminalRunPaths {
                bcode_runtime: None,
                session_cwd: None,
                artifact_dir: Some(dir.path()),
                inputs: None,
                primary_presentation: None,
            },
            &environment,
        );
        watcher.join().expect("watcher");
        assert!(response.is_error);
        assert!(response.output.contains("cancelled"), "{}", response.output);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn terminal_capture_finishes_when_controlling_session_exits_with_inherited_stdin() {
        let environment = isolated_config_environment("inherited-stdin-eof");
        let dir = tempfile::tempdir().expect("artifacts");
        let response = run_terminal_shell_command_with_environment(
            unobserved(),
            &bcode_plugin_sdk::ServiceCancellation::default(),
            bcode_plugin_sdk::TransientProgressLimits::default(),
            "inherited-stdin-eof",
            &ShellRunArguments {
                background: None,
                leave_running: None,
            env_mode: None,
                command: "python3 -c 'import subprocess; subprocess.Popen([\"sleep\", \"2\"], start_new_session=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL); print(\"launched\")'".to_owned(),
                cwd: None,
                timeout_ms: Some(10_000),
                columns: Some(80),
                rows: Some(24),
                format_commands: None,
            },
            json!({}),
            TerminalRunPaths {
                bcode_runtime: None,
                session_cwd: None,
                artifact_dir: Some(dir.path()),
                inputs: None,
                primary_presentation: None,
            },
            &environment,
        );
        assert!(!response.is_error, "{}", response.output);
        let output: serde_json::Value = serde_json::from_str(&response.output).unwrap();
        assert_eq!(output["exit_code"], 0);
        assert_eq!(output["timed_out"], false);
        assert_eq!(output["cancelled"], false);
        assert!(output["output"].as_str().unwrap().contains("launched"));
        assert!(response.result.is_some(), "EOF permits complete replay");
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_working_directory_is_refused_rather_than_replaced() {
        let environment = isolated_config_environment("missing-cwd");
        let dir = tempfile::tempdir().expect("artifacts");
        let missing = dir.path().join("does-not-exist");
        let marker = dir.path().join("ran");
        let response = run_terminal_shell_command_with_environment(
            unobserved(),
            &bcode_plugin_sdk::ServiceCancellation::default(),
            bcode_plugin_sdk::TransientProgressLimits::default(),
            "missing-cwd",
            &ShellRunArguments {
                background: None,
                leave_running: None,
                env_mode: None,
                command: format!("touch {}", marker.display()),
                cwd: Some(missing),
                timeout_ms: Some(10_000),
                columns: Some(80),
                rows: Some(24),
                format_commands: None,
            },
            json!({}),
            TerminalRunPaths {
                bcode_runtime: None,
                session_cwd: None,
                artifact_dir: Some(dir.path()),
                inputs: None,
                primary_presentation: None,
            },
            &environment,
        );
        // Running anywhere else (the home directory, say) could act on the wrong files.
        assert!(response.is_error, "{}", response.output);
        assert!(
            response.output.contains("does not exist"),
            "{}",
            response.output
        );
        assert!(!marker.exists(), "the command must not run");
    }

    #[cfg(unix)]
    #[test]
    fn terminal_output_flood_cannot_extend_deadline() {
        let environment = isolated_config_environment("output-flood");
        let dir = tempfile::tempdir().expect("artifacts");
        let started = Instant::now();
        let response = run_terminal_shell_command_with_environment(
            unobserved(),
            &bcode_plugin_sdk::ServiceCancellation::default(),
            bcode_plugin_sdk::TransientProgressLimits::default(),
            "output-flood",
            &ShellRunArguments {
                background: None,
                leave_running: None,
                env_mode: None,
                command: "cat /dev/zero".to_owned(),
                cwd: None,
                timeout_ms: Some(100),
                columns: Some(80),
                rows: Some(24),
                format_commands: None,
            },
            json!({}),
            TerminalRunPaths {
                bcode_runtime: None,
                session_cwd: None,
                artifact_dir: Some(dir.path()),
                inputs: None,
                primary_presentation: None,
            },
            &environment,
        );
        assert!(response.is_error);
        assert!(started.elapsed() < Duration::from_secs(2));
        if let Ok(output) = serde_json::from_str::<serde_json::Value>(&response.output) {
            assert_eq!(output["timed_out"], true);
        } else {
            assert!(response.output.contains("timed out"));
        }
    }

    #[test]
    fn capture_publishes_producer_plain_semantics_without_browser_terminal_data() {
        let latest = Arc::new(StdMutex::new(None));
        let output = read_limited_streaming(
            std::io::Cursor::new(b"loading 1\rloading 2\x1b[31m red\x1b[0m\nfinished\n"),
            &unobserved(),
            "semantic-capture",
            &ShellVisualStreamContext {
                columns: 80,
                rows: 24,
                timeout_ms: DEFAULT_SHELL_TIMEOUT_MS,
                arguments: json!({"command":"run"}),
                primary_presentation: None,
                prelude_markers: PreludeGateMarkers::default(),
                progress_limits: bcode_plugin_sdk::TransientProgressLimits::default(),
                cancellation: bcode_plugin_sdk::ServiceCancellation::default(),
            },
            TerminalStreamPaths {
                semantic: Some(Arc::clone(&latest)),
                commits: None,
                budget: None,
                clean: None,
                raw: None,
                replay: None,
                recording: None,
                recording_ready: None,
            },
        )
        .unwrap();
        let snapshot = latest.lock().unwrap().take().expect("semantic snapshot");
        assert_eq!(snapshot.command, "run");
        assert!(snapshot.output.contains("loading 2 red"));
        assert!(snapshot.output.contains("finished"));
        assert!(!snapshot.output.contains('\u{1b}'));
        assert_eq!(snapshot.output, output.clean.text);
        assert!(!snapshot.complete);
        assert!(snapshot.output.len() <= MAX_INLINE_TERMINAL_OUTPUT_BYTES);
    }

    #[test]
    fn recording_presentation_coalesces_without_blocking_capture() {
        let latest = Arc::new(StdMutex::new(None));
        let observed = Arc::new(StdMutex::new(Vec::new()));
        let published = Arc::clone(&observed);
        let updates = TerminalCaptureUpdates {
            recording: std::cell::RefCell::new(None),
            recording_pending: std::cell::Cell::new(false),
            semantic: Arc::new(StdMutex::new(None)),
            presentation: None,
            latest: Arc::clone(&latest),
            observer: Arc::new(move |commit, _| {
                published.lock().expect("observed").push(commit);
                true
            }),
        };
        for revision in 1..=1_000 {
            *latest.lock().expect("latest") = Some(recording::ShellRecordingCommit {
                path: PathBuf::from("recording.bcsr"),
                committed_bytes: revision,
                finalized: revision == 1_000,
            });
        }
        updates.publish();
        updates.publish();
        let observed = observed.lock().expect("observed");
        assert_eq!(observed.len(), 1);
        assert_eq!(observed[0].committed_bytes, 1_000);
        assert!(observed[0].finalized);
        drop(observed);
    }

    #[test]
    fn cadence_deferred_recording_is_retried_without_more_capture() {
        let commit = recording::ShellRecordingCommit {
            path: PathBuf::from("quiet.bcsr.partial"),
            committed_bytes: recording::RECORDING_HEADER_AND_START_BYTES + 10,
            finalized: false,
        };
        let calls = Arc::new(StdMutex::new(Vec::new()));
        let observed = Arc::clone(&calls);
        let updates = TerminalCaptureUpdates {
            semantic: Arc::new(StdMutex::new(None)),
            presentation: None,
            latest: Arc::new(StdMutex::new(Some(commit.clone()))),
            recording: std::cell::RefCell::new(None),
            recording_pending: std::cell::Cell::new(false),
            observer: Arc::new(move |commit, _| {
                let mut calls = observed.lock().expect("calls");
                calls.push(commit);
                calls.len() == 2
            }),
        };
        updates.publish();
        updates.publish();
        updates.publish();
        assert_eq!(*calls.lock().expect("calls"), vec![commit.clone(), commit]);
    }

    #[test]
    fn shell_budget_wait_observes_cancellation_and_deadline() {
        let (_sender, receiver) = std::sync::mpsc::channel::<()>();
        let cancellation = bcode_plugin_sdk::ServiceCancellation::default();
        let budget = ShellExecutionBudget {
            deadline: Instant::now() + Duration::from_millis(30),
            cancellation: cancellation.clone(),
            clock: crate::wait_clock::WaitClock::default(),
        };
        assert!(
            budget
                .receive(&receiver)
                .expect_err("deadline")
                .contains("timed out")
        );
        let budget = ShellExecutionBudget {
            deadline: Instant::now() + Duration::from_secs(10),
            cancellation: cancellation.clone(),
            clock: crate::wait_clock::WaitClock::default(),
        };
        cancellation.cancel();
        let started = Instant::now();
        assert!(
            budget
                .receive(&receiver)
                .expect_err("cancelled")
                .contains("cancelled")
        );
        assert!(started.elapsed() < Duration::from_millis(50));
    }

    #[cfg(unix)]
    #[test]
    fn binary_terminal_recording_preserves_exact_bytes() {
        let environment = isolated_config_environment("binary-terminal");
        let dir = tempfile::tempdir().expect("artifacts");
        let response = run_terminal_shell_command_with_environment(
            unobserved(),
            &bcode_plugin_sdk::ServiceCancellation::default(),
            bcode_plugin_sdk::TransientProgressLimits::default(),
            "binary-terminal",
            &ShellRunArguments {
                background: None,
                leave_running: None,
                env_mode: None,
                command: "head -c 1048576 /dev/zero".to_owned(),
                cwd: None,
                timeout_ms: Some(10_000),
                columns: Some(80),
                rows: Some(24),
                format_commands: None,
            },
            json!({}),
            TerminalRunPaths {
                bcode_runtime: None,
                session_cwd: None,
                artifact_dir: Some(dir.path()),
                inputs: None,
                primary_presentation: None,
            },
            &environment,
        );
        assert!(!response.is_error, "{}", response.output);
        assert!(response.output.len() <= MAX_INLINE_TERMINAL_OUTPUT_BYTES + 1_024);
        let Some(ToolInvocationResult::Artifact { artifact }) = response.result else {
            panic!("expected recording");
        };
        let reference = artifact
            .refs
            .iter()
            .find(|r| r.key == SHELL_RECORDING_REF_KEY)
            .expect("recording");
        let path = url::Url::parse(reference.storage_uri.as_deref().expect("URI"))
            .expect("URL")
            .to_file_path()
            .expect("path");
        let (summary, frames) = recording::read_recording(&path).expect("complete recording");
        assert_eq!(summary.output_bytes, 1_048_576);
        for frame in frames {
            if let recording::ShellRecordingFrame::Output { bytes, .. } = frame {
                assert!(bytes.iter().all(|byte| *byte == 0));
            }
        }
    }

    #[derive(Debug)]
    struct PendingTerminalChild {
        killed: bool,
    }

    impl terminal_process::TerminalChild for PendingTerminalChild {
        fn try_wait(&mut self) -> std::io::Result<Option<terminal_process::TerminalExit>> {
            Ok(self.killed.then(|| terminal_process::TerminalExit {
                code: 1,
                signal: Some("killed".to_owned()),
            }))
        }

        fn terminate(&mut self) -> std::io::Result<()> {
            self.killed = true;
            Ok(())
        }

        fn size(&self) -> std::io::Result<(u16, u16)> {
            Ok((80, 24))
        }

        fn resize(&self, _columns: u16, _rows: u16) -> std::io::Result<()> {
            Ok(())
        }

        fn write_input(&self, _bytes: &[u8]) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn terminal_wait_cancels_and_kills_promptly() {
        let mut child = PendingTerminalChild { killed: false };
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let cancellation = bcode_plugin_sdk::ServiceCancellation::new(cancelled);
        let started = Instant::now();
        let status = wait_for_terminal_shell_status(
            &mut child,
            &cancellation,
            Duration::from_secs(10),
            &crate::wait_clock::WaitClock::default(),
            "cancel-test",
            2,
            &unobserved(),
            None,
            None,
        )
        .expect("cancelled child status");

        assert!(status.cancelled);
        assert!(!status.timed_out);
        assert!(!status.success);
        assert!(started.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn terminal_wait_times_out_kills_and_reports_status_promptly() {
        let mut child = PendingTerminalChild { killed: false };
        let started = Instant::now();
        let status = wait_for_terminal_shell_status(
            &mut child,
            &bcode_plugin_sdk::ServiceCancellation::default(),
            Duration::ZERO,
            &crate::wait_clock::WaitClock::default(),
            "timeout-test",
            2,
            &unobserved(),
            None,
            None,
        )
        .expect("timed-out child status");

        assert!(status.timed_out);
        assert!(!status.cancelled);
        assert!(!status.success);
        assert!(started.elapsed() < Duration::from_millis(100));
    }

    struct FixedChunkReader {
        remaining_bytes: usize,
        chunk: Vec<u8>,
    }

    impl Read for FixedChunkReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if self.remaining_bytes == 0 {
                return Ok(0);
            }
            let len = self.chunk.len().min(buffer.len()).min(self.remaining_bytes);
            buffer[..len].copy_from_slice(&self.chunk[..len]);
            self.remaining_bytes = self.remaining_bytes.saturating_sub(len);
            Ok(len)
        }
    }

    #[derive(Debug)]
    struct PublicationWorkloadMetrics {
        publication_count: usize,
        average_committed_delta: u64,
        maximum_committed_delta: u64,
        maximum_interarrival_us: u64,
        ipc_bytes: usize,
    }

    fn publication_workload_metrics(events: &[TimedEvent]) -> PublicationWorkloadMetrics {
        let mut previous_bytes = 0_u64;
        let mut committed_deltas = Vec::new();
        let mut ipc_bytes = 0_usize;
        for event in events {
            let encoded =
                bmux_plugin_sdk::encode_service_message(&event.event).expect("event encodes");
            ipc_bytes = ipc_bytes.saturating_add(encoded.len());
            let Ok(bcode_tool::TypedToolEvent::Presentation(update)) =
                bcode_tool::TypedToolEvent::from_event(event.event.clone())
            else {
                panic!("artifact presentation update");
            };
            assert_eq!(
                update.identity,
                bcode_tool::ToolPresentationIdentity::Primary
            );
            let artifact = update.artifact.expect("artifact revision");
            let delta = artifact.committed_bytes.saturating_sub(previous_bytes);
            previous_bytes = artifact.committed_bytes;
            if !artifact.finalized {
                committed_deltas.push(delta);
            }
        }
        PublicationWorkloadMetrics {
            publication_count: events.len(),
            average_committed_delta: committed_deltas
                .iter()
                .copied()
                .sum::<u64>()
                .checked_div(u64::try_from(committed_deltas.len()).unwrap_or(u64::MAX))
                .unwrap_or(0),
            maximum_committed_delta: committed_deltas.iter().copied().max().unwrap_or(0),
            maximum_interarrival_us: events
                .windows(2)
                .map(|window| {
                    u64::try_from(
                        window[1]
                            .observed_at
                            .saturating_duration_since(window[0].observed_at)
                            .as_micros(),
                    )
                    .unwrap_or(u64::MAX)
                })
                .max()
                .unwrap_or(0),
            ipc_bytes,
        }
    }

    #[derive(Debug)]
    struct ChunkWorkloadMetrics {
        raw_bytes: usize,
        recording_bytes: u64,
        raw_update_count: usize,
        publication_count: usize,
        average_committed_delta: u64,
        maximum_committed_delta: u64,
        maximum_interarrival_us: u64,
        ipc_bytes: usize,
        wall_time: Duration,
    }

    fn run_output_chunk_workload(output_bytes: usize, chunk_bytes: usize) -> ChunkWorkloadMetrics {
        let chunks = output_bytes.div_ceil(chunk_bytes);
        let started = Instant::now();
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("many-chunks.bcsr");
        let events = Arc::new(Mutex::new(Vec::<TimedEvent>::new()));
        let observed = Arc::clone(&events);
        let emitter = ToolEventSink::new(move |event| {
            observed.lock().expect("event lock").push(TimedEvent {
                event,
                observed_at: Instant::now(),
            });
            Ok(())
        });
        let mut output = read_limited_streaming(
            FixedChunkReader {
                remaining_bytes: output_bytes,
                chunk: vec![b'x'; chunk_bytes],
            },
            &emitter,
            "many-chunks",
            &ShellVisualStreamContext {
                columns: 80,
                rows: 24,
                timeout_ms: DEFAULT_SHELL_TIMEOUT_MS,
                arguments: serde_json::Value::Null,
                primary_presentation: None,
                prelude_markers: PreludeGateMarkers::default(),
                progress_limits: bcode_plugin_sdk::TransientProgressLimits::default(),
                cancellation: bcode_plugin_sdk::ServiceCancellation::default(),
            },
            TerminalStreamPaths {
                semantic: None,
                clean: None,
                raw: None,
                replay: None,
                recording: Some(path.clone()),
                recording_ready: None,
                budget: None,
                commits: None,
            },
        )
        .expect("stream chunks");
        output
            .recording_writer
            .take()
            .expect("recording writer")
            .finish(u64::MAX, Some(0), None, false, false)
            .expect("finish recording");

        let events = events.lock().expect("events");
        let publication = publication_workload_metrics(&events);
        drop(events);
        let recording_bytes = std::fs::metadata(&path).expect("recording metadata").len();
        let raw_bytes = output_bytes;
        assert!(publication.publication_count <= chunks.saturating_mul(2).saturating_add(2));
        let (_, frames) = recording::read_recording(&path).expect("recording");
        let exact_output_bytes = frames
            .iter()
            .filter_map(|frame| match frame {
                recording::ShellRecordingFrame::Output { bytes, .. } => Some(bytes.len()),
                _ => None,
            })
            .sum::<usize>();
        assert_eq!(exact_output_bytes, raw_bytes);
        ChunkWorkloadMetrics {
            raw_bytes,
            recording_bytes,
            raw_update_count: chunks,
            publication_count: publication.publication_count,
            average_committed_delta: publication.average_committed_delta,
            maximum_committed_delta: publication.maximum_committed_delta,
            maximum_interarrival_us: publication.maximum_interarrival_us,
            ipc_bytes: publication.ipc_bytes,
            wall_time: started.elapsed(),
        }
    }

    #[test]
    #[ignore = "manual deterministic performance baseline"]
    fn live_shell_output_chunk_baseline_report() {
        const OUTPUT_VOLUMES: [usize; 3] = [64 * 1024, 1024 * 1024, 8 * 1024 * 1024];
        const CHUNK_BYTES: [usize; 3] = [17, 4 * 1024, 16 * 1024];

        for output_bytes in OUTPUT_VOLUMES {
            for chunk_bytes in CHUNK_BYTES {
                let metrics = run_output_chunk_workload(output_bytes, chunk_bytes);
                println!(
                    "BCODE_PERF_CASE {}",
                    serde_json::json!({
                        "domain": "shell_output",
                        "output_bytes": metrics.raw_bytes,
                        "chunk_bytes": chunk_bytes,
                        "recording_bytes": metrics.recording_bytes,
                        "raw_updates": metrics.raw_update_count,
                        "published_updates": metrics.publication_count,
                        "average_committed_delta": metrics.average_committed_delta,
                        "maximum_committed_delta": metrics.maximum_committed_delta,
                        "maximum_interarrival_us": metrics.maximum_interarrival_us,
                        "ipc_bytes": metrics.ipc_bytes,
                        "wall_us": u64::try_from(metrics.wall_time.as_micros()).unwrap_or(u64::MAX),
                    })
                );
            }
        }
    }

    #[test]
    fn deterministic_output_chunk_matrix_preserves_exact_bytes_and_expected_updates() {
        const OUTPUT_VOLUMES: [usize; 3] = [64 * 1024, 1024 * 1024, 8 * 1024 * 1024];
        const CHUNK_BYTES: [usize; 3] = [17, 4 * 1024, 16 * 1024];

        for output_bytes in OUTPUT_VOLUMES {
            for chunk_bytes in CHUNK_BYTES {
                let chunks = output_bytes.div_ceil(chunk_bytes);
                let metrics = run_output_chunk_workload(output_bytes, chunk_bytes);
                assert_eq!(metrics.raw_bytes, output_bytes);
                assert_eq!(metrics.raw_update_count, chunks);
                let timer_publications = usize::try_from(
                    metrics
                        .wall_time
                        .as_millis()
                        .div_ceil(Duration::from_millis(16).as_millis()),
                )
                .unwrap_or(usize::MAX);
                let maximum_publications = usize::try_from(metrics.recording_bytes)
                    .unwrap_or(usize::MAX)
                    .div_ceil(64 * 1024)
                    .saturating_add(timer_publications)
                    .saturating_add(2);
                assert!(metrics.publication_count <= maximum_publications);
                assert!(metrics.recording_bytes >= u64::try_from(output_bytes).unwrap_or(u64::MAX));
                assert!(metrics.ipc_bytes > 0);
            }
        }
    }

    #[test]
    fn thousands_of_small_pty_chunks_emit_only_linear_artifact_notifications() {
        let metrics = run_output_chunk_workload(4_096 * 17, 17);
        assert!(
            metrics.recording_bytes
                <= u64::try_from(metrics.raw_bytes.saturating_mul(6)).unwrap_or(u64::MAX)
        );
        assert!(metrics.ipc_bytes <= metrics.raw_bytes.saturating_mul(64));
    }

    #[test]
    fn live_notification_transport_scales_linearly_with_recording_input() {
        let small = run_output_chunk_workload(512 * 17, 17);
        let large = run_output_chunk_workload(4_096 * 17, 17);
        let input_scale = large.raw_bytes / small.raw_bytes;

        assert_eq!(input_scale, 8);
        assert!(large.raw_update_count <= small.raw_update_count.saturating_mul(input_scale));
        assert!(large.publication_count <= small.publication_count.saturating_mul(input_scale));
        assert!(
            large.ipc_bytes
                <= small
                    .ipc_bytes
                    .saturating_mul(input_scale)
                    .saturating_mul(2)
        );
        assert!(
            large.recording_bytes
                <= small
                    .recording_bytes
                    .saturating_mul(u64::try_from(input_scale).expect("scale"))
                    .saturating_mul(2)
        );
    }

    #[test]
    fn recording_emits_only_bounded_artifact_notifications() {
        let bytes = b"first\rsecond\n\x1b[31mred\x1b[0m\n";
        let context = ShellVisualStreamContext {
            columns: 80,
            rows: 24,
            timeout_ms: DEFAULT_SHELL_TIMEOUT_MS,
            arguments: serde_json::Value::Null,
            primary_presentation: None,
            prelude_markers: PreludeGateMarkers::default(),
            progress_limits: bcode_plugin_sdk::TransientProgressLimits::default(),
            cancellation: bcode_plugin_sdk::ServiceCancellation::default(),
        };
        let (baseline_emitter, baseline_events) = bcode_plugin_sdk::tool_events::recording();
        read_limited_streaming(
            std::io::Cursor::new(bytes),
            &baseline_emitter,
            "call",
            &context,
            TerminalStreamPaths {
                semantic: None,
                clean: None,
                raw: None,
                replay: None,
                recording: None,
                recording_ready: None,
                budget: None,
                commits: None,
            },
        )
        .expect("baseline stream");

        let dir = tempfile::tempdir().expect("temp dir");
        let (recorded_emitter, recorded_events) = bcode_plugin_sdk::tool_events::recording();
        let mut recorded_output = read_limited_streaming(
            std::io::Cursor::new(bytes),
            &recorded_emitter,
            "call",
            &context,
            TerminalStreamPaths {
                semantic: None,
                clean: None,
                raw: None,
                replay: None,
                recording: Some(dir.path().join("recording.bcsr")),
                recording_ready: None,
                budget: None,
                commits: None,
            },
        )
        .expect("recorded stream");
        recorded_output
            .recording_writer
            .take()
            .expect("recording writer")
            .finish(1, Some(0), None, false, false)
            .expect("finish recording");

        assert_eq!(baseline_events.all(), []);
        let updates = recorded_events.presentations();
        assert_ne!(updates, []);
        assert_eq!(updates.len(), recorded_events.all().len());
        assert!(updates.iter().all(|update| {
            update.identity == bcode_tool::ToolPresentationIdentity::Primary
                && update.artifact.is_some()
        }));
    }

    #[cfg(feature = "tui")]
    #[test]
    fn authoritative_recording_replays_the_same_prelude_filtered_bytes_as_live() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("filtered.bcsr");
        let mut output = read_limited_streaming(
            std::io::Cursor::new(b"hidden prelude\n__MARK__\nvisible\n"),
            &unobserved(),
            "call",
            &ShellVisualStreamContext {
                columns: 80,
                rows: 24,
                timeout_ms: DEFAULT_SHELL_TIMEOUT_MS,
                arguments: serde_json::Value::Null,
                primary_presentation: None,
                prelude_markers: PreludeGateMarkers {
                    live: vec!["__MARK__".to_owned()],
                    replay: vec!["__MARK__".to_owned()],
                    clean: vec!["__MARK__".to_owned()],
                },
                progress_limits: bcode_plugin_sdk::TransientProgressLimits::default(),
                cancellation: bcode_plugin_sdk::ServiceCancellation::default(),
            },
            TerminalStreamPaths {
                semantic: None,
                clean: None,
                raw: None,
                replay: None,
                recording: Some(path.clone()),
                recording_ready: None,
                budget: None,
                commits: None,
            },
        )
        .expect("stream output");
        output
            .recording_writer
            .take()
            .expect("recording writer")
            .finish(u64::MAX, Some(0), None, false, false)
            .expect("finish recording");
        let (summary, frames) = recording::read_recording(&path).expect("read recording");
        let replay = crate::shell_run_tui::decode_recording_replay(&summary, frames);

        assert_eq!(output.replay.text, "visible\n");
        assert_eq!(replay.output, "visible\n");
    }

    #[test]
    fn prelude_gate_config_can_keep_prelude_in_clean_output() {
        let output = read_limited_streaming(
            std::io::Cursor::new(b"prelude\n__MARK__\nhello\n"),
            &unobserved(),
            "call",
            &ShellVisualStreamContext {
                columns: 80,
                rows: 24,
                timeout_ms: DEFAULT_SHELL_TIMEOUT_MS,
                arguments: serde_json::Value::Null,
                primary_presentation: None,
                prelude_markers: PreludeGateMarkers {
                    live: vec!["__MARK__".to_string()],
                    replay: vec!["__MARK__".to_string()],
                    clean: Vec::new(),
                },
                progress_limits: bcode_plugin_sdk::TransientProgressLimits::default(),
                cancellation: bcode_plugin_sdk::ServiceCancellation::default(),
            },
            TerminalStreamPaths {
                semantic: None,
                clean: None,
                raw: None,
                replay: None,
                recording: None,
                recording_ready: None,
                budget: None,
                commits: None,
            },
        )
        .expect("stream should read");

        assert_eq!(output.replay.text, "hello\n");
        assert_eq!(output.clean.text, "prelude\n__MARK__\nhello\n");
    }

    #[test]
    fn prelude_gate_config_can_keep_prelude_in_replay_output() {
        let output = read_limited_streaming(
            std::io::Cursor::new(b"prelude\n__MARK__\nhello\n"),
            &unobserved(),
            "call",
            &ShellVisualStreamContext {
                columns: 80,
                rows: 24,
                timeout_ms: DEFAULT_SHELL_TIMEOUT_MS,
                arguments: serde_json::Value::Null,
                primary_presentation: None,
                prelude_markers: PreludeGateMarkers {
                    live: vec!["__MARK__".to_string()],
                    replay: Vec::new(),
                    clean: vec!["__MARK__".to_string()],
                },
                progress_limits: bcode_plugin_sdk::TransientProgressLimits::default(),
                cancellation: bcode_plugin_sdk::ServiceCancellation::default(),
            },
            TerminalStreamPaths {
                semantic: None,
                clean: None,
                raw: None,
                replay: None,
                recording: None,
                recording_ready: None,
                budget: None,
                commits: None,
            },
        )
        .expect("stream should read");

        assert_eq!(output.replay.text, "prelude\n__MARK__\nhello\n");
        assert_eq!(output.clean.text, "hello\n");
    }

    #[test]
    fn terminal_response_uses_replay_pty_artifact_when_direnv_prelude_was_suppressed() {
        let replay_path = std::env::temp_dir().join("replay.txt");
        let raw = LimitedOutput {
            text: "direnv: loading\n__BCODE_DIRENV_READY_call__\n\u{1b}[31mhello\u{1b}[0m\n"
                .to_string(),
            original_bytes: 61,
            retained_bytes: 61,
            truncated: false,
        };
        let replay = LimitedOutput {
            text: "\u{1b}[31mhello\u{1b}[0m\n".to_string(),
            original_bytes: 15,
            retained_bytes: 15,
            truncated: false,
        };
        let clean = LimitedOutput {
            text: "hello\n".to_string(),
            original_bytes: 6,
            retained_bytes: 6,
            truncated: false,
        };
        let response = terminal_shell_response(
            "call",
            TerminalShellResponseInput {
                arguments: &ShellRunArguments {
                    background: None,
                    leave_running: None,
                    env_mode: None,
                    command: "echo hello".to_string(),
                    cwd: None,
                    timeout_ms: None,
                    columns: Some(80),
                    rows: Some(24),
                    format_commands: None,
                },
                cwd: None,
                status: TerminalShellStatus {
                    exit_code: 0,
                    signal: None,
                    success: true,
                    timed_out: false,
                    cancelled: false,
                },
                started: Instant::now(),
                stream_output: &TerminalStreamOutput {
                    clean_head: String::new(),
                    clean_lines: 0,
                    raw,
                    replay,
                    clean,
                    raw_artifact_path: Some(PathBuf::from("/tmp/raw.txt")),
                    replay_artifact_path: Some(replay_path),
                    clean_artifact_path: Some(PathBuf::from("/tmp/clean.txt")),
                    recording_path: None,
                    recording_writer: None,
                    prelude_suppressed: true,
                },
                columns: 80,
                rows: 24,
                format_commands: true,
                presentation_policy: bcode_config::ShellOutputPresentationPolicy::default(),
                environment_notice: None,
                model_context_chars: 4_000,
                recording_ref: None,
            },
        )
        .expect("terminal response should encode");

        let ShellRunResult::Terminal { output_tail, .. } =
            shell_result_from_artifact(&response).expect("expected shell artifact")
        else {
            panic!("expected semantic terminal shell result");
        };
        assert_eq!(output_tail, "\u{1b}[31mhello\u{1b}[0m\n");
        assert!(!output_tail.contains("direnv:"));
        assert!(!output_tail.contains("__BCODE_DIRENV_READY_"));
        let Some(ToolInvocationResult::Artifact { artifact }) = response.result else {
            panic!("expected artifact result");
        };
        assert!(
            artifact
                .refs
                .iter()
                .any(|reference| reference.key == "clean_output")
        );
        let replay_ref = artifact
            .refs
            .iter()
            .find(|reference| reference.key == TERMINAL_PTY_STREAM_REF_KEY)
            .expect("replay pty ref should exist");
        assert_eq!(
            replay_ref.storage_uri,
            Some(
                url::Url::from_file_path(std::env::temp_dir().join("replay.txt"))
                    .expect("absolute path")
                    .to_string()
            )
        );
    }

    #[test]
    fn terminal_response_keeps_raw_artifact_when_direnv_marker_was_absent() {
        let raw = LimitedOutput {
            text: "direnv error\n".to_string(),
            original_bytes: 13,
            retained_bytes: 13,
            truncated: false,
        };
        let replay = raw.clone();
        let clean = raw.clone();
        let response = terminal_shell_response(
            "call",
            TerminalShellResponseInput {
                arguments: &ShellRunArguments {
                    background: None,
                    leave_running: None,
                    env_mode: None,
                    command: "echo hello".to_string(),
                    cwd: None,
                    timeout_ms: None,
                    columns: Some(80),
                    rows: Some(24),
                    format_commands: None,
                },
                cwd: None,
                status: TerminalShellStatus {
                    exit_code: 1,
                    signal: None,
                    success: false,
                    timed_out: false,
                    cancelled: false,
                },
                started: Instant::now(),
                stream_output: &TerminalStreamOutput {
                    clean_head: String::new(),
                    clean_lines: 0,
                    raw,
                    replay,
                    clean,
                    raw_artifact_path: Some(PathBuf::from("/tmp/raw.txt")),
                    replay_artifact_path: Some(PathBuf::from("/tmp/replay.txt")),
                    clean_artifact_path: Some(PathBuf::from("/tmp/clean.txt")),
                    recording_path: None,
                    recording_writer: None,
                    prelude_suppressed: false,
                },
                columns: 80,
                rows: 24,
                format_commands: true,
                presentation_policy: bcode_config::ShellOutputPresentationPolicy::default(),
                environment_notice: None,
                model_context_chars: 4_000,
                recording_ref: None,
            },
        )
        .expect("terminal response should encode");

        let Some(ToolInvocationResult::Artifact { artifact }) = response.result else {
            panic!("expected artifact result");
        };
        assert!(
            artifact
                .refs
                .iter()
                .any(|reference| reference.key == TERMINAL_PTY_STREAM_REF_KEY)
        );
    }

    #[cfg(unix)]
    fn write_stand_in_direnv(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    #[cfg(unix)]
    fn run_with_stand_in_direnv(
        tool_call_id: &str,
        arguments: &ShellRunArguments,
        config: &ShellToolConfig,
        clock: &crate::wait_clock::WaitClock,
        stand_in: &Path,
    ) -> Result<ToolInvocationResponse, String> {
        run_terminal_shell_command_inner(
            unobserved(),
            &bcode_plugin_sdk::ServiceCancellation::default(),
            bcode_plugin_sdk::TransientProgressLimits::default(),
            tool_call_id,
            arguments,
            json!({}),
            TerminalRunPaths {
                bcode_runtime: None,
                session_cwd: None,
                artifact_dir: None,
                inputs: None,
                primary_presentation: None,
            },
            &bcode_config::ProcessConfigEnvironment,
            Some(config),
            clock,
            stand_in.as_os_str(),
        )
    }

    #[cfg(unix)]
    #[test]
    fn slow_direnv_load_does_not_consume_command_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dunce::canonicalize(dir.path()).unwrap();
        let envrc = workspace.join(".envrc");
        std::fs::write(&envrc, "export BCODE_SLOW_DIRENV=loaded_ok\n").unwrap();
        let entered = workspace.join("direnv-entered");
        let release = workspace.join("direnv-release");
        let stand_in = write_stand_in_direnv(
            &workspace,
            "slow-direnv",
            &format!(
                r#"case "$1" in
  version) echo "2.35.0" ;;
  status) printf '{{"state":{{"foundRC":{{"allowed":0,"path":"%s"}}}}}}' '{}' ;;
  exec)
    shift 2
    touch '{}'
    while [ ! -f '{}' ]; do sleep 0.01; done
    export BCODE_SLOW_DIRENV="loaded_ok"
    exec "$@"
    ;;
  *) exit 1 ;;
esac"#,
                envrc.display(),
                entered.display(),
                release.display(),
            ),
        );

        let now = Arc::new(StdMutex::new(Instant::now()));
        let clock = {
            let now = Arc::clone(&now);
            crate::wait_clock::WaitClock::injected(move || *now.lock().unwrap())
        };
        let advance_clock = Arc::clone(&now);
        let driver = std::thread::spawn(move || {
            let wait_deadline = Instant::now() + Duration::from_secs(5);
            while !entered.exists() {
                assert!(Instant::now() < wait_deadline, "stand-in direnv never ran");
                std::thread::sleep(Duration::from_millis(10));
            }
            // Advance the clock by far more than the command's own 1s timeout while direnv loads.
            *advance_clock.lock().unwrap() += Duration::from_secs(5);
            std::thread::sleep(Duration::from_millis(30));
            std::fs::write(&release, b"").unwrap();
        });

        let config = ShellToolConfig {
            env: ShellToolEnvConfig {
                mode: ShellToolEnvMode::Auto,
                auto_fallback: ShellToolEnvAutoFallback::Error,
                load_timeout_ms: 30_000,
                ..ShellToolEnvConfig::default()
            },
            ..ShellToolConfig::default()
        };
        let response = run_with_stand_in_direnv(
            "test-slow-direnv",
            &ShellRunArguments {
                background: None,
                leave_running: None,
                env_mode: None,
                command: "printf '%s' \"$BCODE_SLOW_DIRENV\"".to_owned(),
                cwd: Some(workspace),
                timeout_ms: Some(1_000),
                columns: Some(80),
                rows: Some(24),
                format_commands: None,
            },
            &config,
            &clock,
            &stand_in,
        )
        .expect("command with short limit should still run after slow direnv load");
        driver.join().unwrap();

        assert!(!response.is_error, "{}", response.output);
        let value: serde_json::Value = serde_json::from_str(&response.output).unwrap();
        assert_eq!(value["timed_out"], false);
        assert_eq!(value["exit_code"], 0);
        assert_eq!(value["output"].as_str().unwrap().trim(), "loaded_ok");
    }

    #[cfg(unix)]
    #[test]
    fn hanging_direnv_load_is_stopped_and_reports_command_did_not_start() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dunce::canonicalize(dir.path()).unwrap();
        let envrc = workspace.join(".envrc");
        std::fs::write(&envrc, "use flake\n").unwrap();
        let command_started = workspace.join("command-started");
        let loader_pid_file = workspace.join("loader.pid");
        let child_pid_file = workspace.join("child.pid");
        let stand_in = write_stand_in_direnv(
            &workspace,
            "hanging-direnv",
            &format!(
                r#"case "$1" in
  version) echo "2.35.0" ;;
  status) printf '{{"state":{{"foundRC":{{"allowed":0,"path":"%s"}}}}}}' '{}' ;;
  exec)
    echo $$ > '{}'
    (trap '' TERM; sleep 30) &
    echo $! > '{}'
    while :; do sleep 1; done
    ;;
  *) exit 1 ;;
esac"#,
                envrc.display(),
                loader_pid_file.display(),
                child_pid_file.display(),
            ),
        );
        let config = ShellToolConfig {
            env: ShellToolEnvConfig {
                mode: ShellToolEnvMode::Auto,
                auto_fallback: ShellToolEnvAutoFallback::Error,
                load_timeout_ms: 150,
                ..ShellToolEnvConfig::default()
            },
            ..ShellToolConfig::default()
        };
        let error = run_with_stand_in_direnv(
            "test-hanging-direnv",
            &ShellRunArguments {
                background: None,
                leave_running: None,
                env_mode: None,
                command: format!("touch '{}'", command_started.display()),
                cwd: Some(workspace),
                timeout_ms: Some(10_000),
                columns: Some(80),
                rows: Some(24),
                format_commands: None,
            },
            &config,
            &crate::wait_clock::WaitClock::default(),
            &stand_in,
        )
        .unwrap_err();

        assert!(error.contains("direnv"), "{error}");
        assert!(error.contains("timed out"), "{error}");
        assert!(error.contains("command did not start"), "{error}");
        assert!(error.contains("safe to run again"), "{error}");
        assert!(error.contains("env_mode"), "{error}");
        assert!(
            !command_started.exists(),
            "command must never start when direnv times out"
        );
        for (label, pid_file) in [
            ("hanging direnv leader", &loader_pid_file),
            ("hanging direnv descendant", &child_pid_file),
        ] {
            let pid: u32 = std::fs::read_to_string(pid_file)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
            assert!(
                crate::job_supervisor::ProcessIdentity::of(pid)
                    .started
                    .is_none(),
                "{label} (pid {pid}) was not stopped"
            );
            #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
            {
                let identity = crate::job_supervisor::ProcessIdentity { pid, started: None };
                assert!(!identity.alive(), "{label} (pid {pid}) was not stopped");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn direnv_bash_env_hook_runs_only_once_for_command() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dunce::canonicalize(dir.path()).unwrap();
        let envrc = workspace.join(".envrc");
        std::fs::write(&envrc, "export BASH_ENV=./hook.sh\n").unwrap();
        let hook_runs = workspace.join("hook-runs.log");
        let observed_count = workspace.join("observed-count.txt");
        let hook = workspace.join("hook.sh");
        std::fs::write(
            &hook,
            format!(
                "echo ran >> '{}'\nexport BCODE_BASH_ENV_COUNT=\"${{BCODE_BASH_ENV_COUNT}}x\"\n",
                hook_runs.display()
            ),
        )
        .unwrap();
        let stand_in = write_stand_in_direnv(
            &workspace,
            "hook-direnv",
            &format!(
                r#"case "$1" in
  version) echo "2.35.0" ;;
  status) printf '{{"state":{{"foundRC":{{"allowed":0,"path":"%s"}}}}}}' '{}' ;;
  exec)
    shift 2
    export BASH_ENV='{}'
    exec "$@"
    ;;
  *) exit 1 ;;
esac"#,
                envrc.display(),
                hook.display(),
            ),
        );
        let config = ShellToolConfig {
            env: ShellToolEnvConfig {
                mode: ShellToolEnvMode::Auto,
                auto_fallback: ShellToolEnvAutoFallback::Error,
                load_timeout_ms: 10_000,
                ..ShellToolEnvConfig::default()
            },
            ..ShellToolConfig::default()
        };
        let response = run_with_stand_in_direnv(
            "test-bash-env-once",
            &ShellRunArguments {
                background: None,
                leave_running: None,
                env_mode: None,
                command: format!(
                    "printf '%s' \"$BCODE_BASH_ENV_COUNT\" > '{}' && printf '%s\\n' \"$BCODE_BASH_ENV_COUNT\"",
                    observed_count.display()
                ),
                cwd: Some(workspace),
                timeout_ms: Some(10_000),
                columns: Some(80),
                rows: Some(24),
                format_commands: None,
            },
            &config,
            &crate::wait_clock::WaitClock::default(),
            &stand_in,
        )
        .unwrap();
        assert!(!response.is_error, "{}", response.output);
        assert_eq!(
            std::fs::read_to_string(&hook_runs).unwrap().lines().count(),
            1,
            "BASH_ENV startup hook must run once for the command, not during direnv capture"
        );
        assert_eq!(
            std::fs::read_to_string(&observed_count).unwrap(),
            "x",
            "BASH_ENV startup hook must run once for the command, not twice"
        );
    }

    #[cfg(unix)]
    #[test]
    fn direnv_env_enumeration_failure_fails_closed_and_does_not_start_command() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dunce::canonicalize(dir.path()).unwrap();
        let envrc = workspace.join(".envrc");
        std::fs::write(&envrc, "export BCODE_PROJECT_SECRET=should_not_leak\n").unwrap();
        let command_started = workspace.join("command-started");
        let stand_in = write_stand_in_direnv(
            &workspace,
            "no-compgen-direnv",
            &format!(
                r#"case "$1" in
  version) echo "2.35.0" ;;
  status) printf '{{"state":{{"foundRC":{{"allowed":0,"path":"%s"}}}}}}' '{}' ;;
  exec)
    shift 2
    echo SECRET_ENUM_STDERR >&2
    export BCODE_PROJECT_SECRET="should_not_leak"
    prog="$1"; shift
    flag1="$1"; shift
    flag2="$1"; shift
    body="$1"; shift
    exec "$prog" "$flag1" "$flag2" "enable -n compgen; $body" "$@"
    ;;
  *) exit 1 ;;
esac"#,
                envrc.display(),
            ),
        );
        let config = ShellToolConfig {
            env: ShellToolEnvConfig {
                mode: ShellToolEnvMode::Auto,
                auto_fallback: ShellToolEnvAutoFallback::Error,
                load_timeout_ms: 10_000,
                ..ShellToolEnvConfig::default()
            },
            ..ShellToolConfig::default()
        };
        let error = run_with_stand_in_direnv(
            "test-enum-fail-closed",
            &ShellRunArguments {
                background: None,
                leave_running: None,
                env_mode: None,
                command: format!("touch '{}'", command_started.display()),
                cwd: Some(workspace),
                timeout_ms: Some(10_000),
                columns: Some(80),
                rows: Some(24),
                format_commands: None,
            },
            &config,
            &crate::wait_clock::WaitClock::default(),
            &stand_in,
        )
        .unwrap_err();

        assert!(error.contains("direnv"), "{error}");
        assert!(error.contains("command did not start"), "{error}");
        assert!(!error.contains("SECRET_ENUM_STDERR"), "{error}");
        assert!(!error.contains("should_not_leak"), "{error}");
        assert!(
            !command_started.exists(),
            "command must not start when direnv environment enumeration fails"
        );
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_commands_in_same_worktree_do_not_load_direnv_against_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dunce::canonicalize(dir.path()).unwrap();
        let envrc = workspace.join(".envrc");
        std::fs::write(&envrc, "use flake\n").unwrap();
        let sub_a = workspace.join("sub-a");
        let sub_b = workspace.join("sub-b");
        std::fs::create_dir_all(&sub_a).unwrap();
        std::fs::create_dir_all(&sub_b).unwrap();
        let active = workspace.join("active-load");
        let overlap = workspace.join("overlap-detected");
        let cache = workspace.join("cache-warm");
        let warm_hits = workspace.join("warm-hits");
        let stand_in = write_stand_in_direnv(
            &workspace,
            "serial-worktree-direnv",
            &format!(
                r#"case "$1" in
  version) echo "2.35.0" ;;
  status) printf '{{"state":{{"foundRC":{{"allowed":0,"path":"%s"}}}}}}' '{}' ;;
  exec)
    shift 2
    if ! mkdir '{}' 2>/dev/null; then echo overlap > '{}'; fi
    if [ -f '{}' ]; then echo warm >> '{}'; else sleep 0.2; touch '{}'; fi
    rmdir '{}'
    export BCODE_WORKTREE_ENV="ready"
    exec "$@"
    ;;
  *) exit 1 ;;
esac"#,
                envrc.display(),
                active.display(),
                overlap.display(),
                cache.display(),
                warm_hits.display(),
                cache.display(),
                active.display(),
            ),
        );
        let config = ShellToolConfig {
            env: ShellToolEnvConfig {
                mode: ShellToolEnvMode::Auto,
                auto_fallback: ShellToolEnvAutoFallback::Error,
                load_timeout_ms: 10_000,
                ..ShellToolEnvConfig::default()
            },
            ..ShellToolConfig::default()
        };
        let handles: Vec<_> = [sub_a, sub_b]
            .into_iter()
            .enumerate()
            .map(|(index, cwd)| {
                let stand_in = stand_in.clone();
                let config = config.clone();
                std::thread::spawn(move || {
                    run_with_stand_in_direnv(
                        &format!("concurrent-{index}"),
                        &ShellRunArguments {
                            background: None,
                            leave_running: None,
                            env_mode: None,
                            command: "printf '%s' \"$BCODE_WORKTREE_ENV\"".to_owned(),
                            cwd: Some(cwd),
                            timeout_ms: Some(10_000),
                            columns: Some(80),
                            rows: Some(24),
                            format_commands: None,
                        },
                        &config,
                        &crate::wait_clock::WaitClock::default(),
                        &stand_in,
                    )
                })
            })
            .collect();
        for handle in handles {
            let response = handle.join().unwrap().unwrap();
            assert!(!response.is_error, "{}", response.output);
            let value: serde_json::Value = serde_json::from_str(&response.output).unwrap();
            assert_eq!(value["output"].as_str().unwrap().trim(), "ready");
        }
        assert!(
            !overlap.exists(),
            "two commands under the same .envrc must not load direnv concurrently"
        );
        assert_eq!(
            std::fs::read_to_string(&warm_hits).unwrap().lines().count(),
            1,
            "second command should hit the warm cache populated by the first load"
        );
    }

    #[cfg(unix)]
    #[test]
    fn call_env_mode_inherit_visibly_skips_direnv_in_same_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dunce::canonicalize(dir.path()).unwrap();
        let envrc = workspace.join(".envrc");
        std::fs::write(&envrc, "export SHOULD_NOT_LOAD=1\n").unwrap();
        let invoked = workspace.join("direnv-was-called");
        let stand_in = write_stand_in_direnv(
            &workspace,
            "must-not-run-direnv",
            &format!("touch '{}'\nexit 99", invoked.display()),
        );
        let config = ShellToolConfig {
            env: ShellToolEnvConfig {
                mode: ShellToolEnvMode::Direnv,
                auto_fallback: ShellToolEnvAutoFallback::Error,
                ..ShellToolEnvConfig::default()
            },
            ..ShellToolConfig::default()
        };
        let response = run_with_stand_in_direnv(
            "test-call-inherit",
            &ShellRunArguments {
                background: None,
                leave_running: None,
                env_mode: Some(ShellRunEnvMode::Inherit),
                command: "printf '%s' \"$PWD\"".to_owned(),
                cwd: Some(workspace.clone()),
                timeout_ms: Some(10_000),
                columns: Some(200),
                rows: Some(24),
                format_commands: None,
            },
            &config,
            &crate::wait_clock::WaitClock::default(),
            &stand_in,
        )
        .unwrap();

        assert!(!response.is_error, "{}", response.output);
        assert!(
            !invoked.exists(),
            "env_mode: inherit must not invoke direnv"
        );
        let value: serde_json::Value = serde_json::from_str(&response.output).unwrap();
        assert_eq!(
            value["output"].as_str().unwrap().trim(),
            workspace.display().to_string()
        );
        let notice = value["environment_notice"].as_str().unwrap();
        assert!(notice.contains("direnv skipped"), "{notice}");
        assert!(notice.contains("inherit"), "{notice}");
        assert!(notice.contains(".envrc"), "{notice}");
    }

    #[cfg(unix)]
    #[test]
    fn blocked_and_denied_envrc_behavior_is_unchanged_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dunce::canonicalize(dir.path()).unwrap();
        let envrc = workspace.join(".envrc");
        std::fs::write(&envrc, "export SECRET=1\n").unwrap();
        let clock = crate::wait_clock::WaitClock::default();
        let make_args = |env_mode| ShellRunArguments {
            background: None,
            leave_running: None,
            env_mode,
            command: "printf ok".to_owned(),
            cwd: Some(workspace.clone()),
            timeout_ms: Some(10_000),
            columns: Some(80),
            rows: Some(24),
            format_commands: None,
        };
        for (allowed_code, state) in [(1_u8, "blocked"), (2_u8, "denied")] {
            let exec_called = workspace.join(format!("exec-called-{allowed_code}"));
            let stand_in = write_stand_in_direnv(
                &workspace,
                &format!("status-direnv-{allowed_code}"),
                &format!(
                    r#"case "$1" in
  version) echo "2.35.0" ;;
  status) printf '{{"state":{{"foundRC":{{"allowed":{allowed_code},"path":"%s"}}}}}}' '{}' ;;
  exec) touch '{}'; exit 1 ;;
  *) exit 1 ;;
esac"#,
                    envrc.display(),
                    exec_called.display(),
                ),
            );
            let open_response = run_with_stand_in_direnv(
                "test-blocked-open",
                &make_args(None),
                &ShellToolConfig::default(),
                &clock,
                &stand_in,
            )
            .unwrap();
            assert!(!open_response.is_error, "{}", open_response.output);
            assert!(!exec_called.exists());
            let value: serde_json::Value = serde_json::from_str(&open_response.output).unwrap();
            assert_eq!(value["output"].as_str().unwrap().trim(), "ok");
            let notice = value["environment_notice"].as_str().unwrap();
            assert!(
                notice.contains("direnv skipped") && notice.contains(state),
                "{notice}"
            );

            let closed_config = ShellToolConfig {
                env: ShellToolEnvConfig {
                    auto_fallback: ShellToolEnvAutoFallback::Error,
                    ..ShellToolEnvConfig::default()
                },
                ..ShellToolConfig::default()
            };
            let closed_err = run_with_stand_in_direnv(
                "test-blocked-closed",
                &make_args(None),
                &closed_config,
                &clock,
                &stand_in,
            )
            .unwrap_err();
            assert!(closed_err.contains(state), "{closed_err}");
            assert!(!exec_called.exists());

            let direnv_config = ShellToolConfig {
                env: ShellToolEnvConfig {
                    mode: ShellToolEnvMode::Direnv,
                    ..ShellToolEnvConfig::default()
                },
                ..ShellToolConfig::default()
            };
            let direnv_err = run_with_stand_in_direnv(
                "test-blocked-explicit-direnv",
                &make_args(None),
                &direnv_config,
                &clock,
                &stand_in,
            )
            .unwrap_err();
            assert!(exec_called.exists());
            assert!(direnv_err.contains("direnv"), "{direnv_err}");
            assert!(direnv_err.contains("command did not start"), "{direnv_err}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn configured_inherit_never_invokes_direnv_and_rejects_widening_override() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dunce::canonicalize(dir.path()).unwrap();
        std::fs::write(workspace.join(".envrc"), "export SHOULD_NOT_LOAD=1\n").unwrap();
        let invoked = workspace.join("direnv-invoked");
        let stand_in = write_stand_in_direnv(
            &workspace,
            "disabled-direnv",
            &format!("touch '{}'\nexit 99", invoked.display()),
        );
        let config = ShellToolConfig {
            env: ShellToolEnvConfig {
                mode: ShellToolEnvMode::Inherit,
                ..ShellToolEnvConfig::default()
            },
            ..ShellToolConfig::default()
        };
        for env_mode in [None, Some(ShellRunEnvMode::Inherit)] {
            let response = run_with_stand_in_direnv(
                "test-configured-inherit",
                &ShellRunArguments {
                    background: None,
                    leave_running: None,
                    env_mode,
                    command: "printf ok".to_owned(),
                    cwd: Some(workspace.clone()),
                    timeout_ms: Some(10_000),
                    columns: Some(80),
                    rows: Some(24),
                    format_commands: None,
                },
                &config,
                &crate::wait_clock::WaitClock::default(),
                &stand_in,
            )
            .unwrap();
            assert!(!response.is_error, "{}", response.output);
        }
        assert!(
            !invoked.exists(),
            "configured mode = inherit must never invoke direnv"
        );
        for widening in ["direnv", "auto"] {
            assert!(
                serde_json::from_value::<ShellRunArguments>(json!({
                    "command": "printf ok",
                    "env_mode": widening
                }))
                .is_err(),
                "env_mode={widening} must be rejected so calls cannot widen configured inherit"
            );
        }
    }

    #[test]
    fn shell_tool_definition_exposes_env_mode_enum() {
        let definition = shell_tool_definition();
        let env_mode = &definition.input_schema["properties"]["env_mode"];
        assert_eq!(env_mode["type"], "string");
        assert_eq!(env_mode["enum"], json!(["inherit"]));
    }

    #[test]
    fn direnv_auto_fallback_is_configurable_and_defaults_open() {
        fn fail(_: Option<&Path>) -> Result<(), String> {
            Err("injected spawn failure".to_owned())
        }
        fn allowed(_: &Path) -> direnv_probe::RcApproval {
            direnv_probe::RcApproval::AllowedOrUnknown
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".envrc"), "").unwrap();
        assert!(matches!(
            select_direnv(Some(dir.path()), ShellToolEnvConfig::default(), fail, allowed),
            Ok(DirenvSelection::Inherit(Some(notice))) if notice.contains("direnv skipped")
        ));
        let closed = ShellToolEnvConfig {
            auto_fallback: ShellToolEnvAutoFallback::Error,
            ..ShellToolEnvConfig::default()
        };
        assert!(
            select_direnv(Some(dir.path()), closed, fail, allowed)
                .unwrap_err()
                .contains("injected spawn failure")
        );
        assert_eq!(
            select_direnv(Some(dir.path()), closed, |_| Ok(()), allowed),
            Ok(DirenvSelection::Use)
        );
        let required = ShellToolEnvConfig {
            mode: ShellToolEnvMode::Direnv,
            ..ShellToolEnvConfig::default()
        };
        assert!(select_direnv(Some(dir.path()), required, fail, allowed).is_err());
        let inherited = ShellToolEnvConfig {
            mode: ShellToolEnvMode::Inherit,
            ..closed
        };
        assert_eq!(
            select_direnv(
                Some(dir.path()),
                inherited,
                |_| panic!("inherit must not probe"),
                |_| panic!("inherit must not read approval")
            ),
            Ok(DirenvSelection::Inherit(None))
        );
    }

    #[test]
    fn blocked_envrc_is_skipped_with_notice_and_never_approved() {
        let dir = tempfile::tempdir().unwrap();
        let envrc = dir.path().join(".envrc");
        std::fs::write(&envrc, "export SECRET=1").unwrap();
        let nested = dir.path().join("src");
        std::fs::create_dir(&nested).unwrap();
        for (approval, state) in [
            (
                direnv_probe::RcApproval::NotAllowed(envrc.clone()),
                "blocked",
            ),
            (direnv_probe::RcApproval::Denied(envrc.clone()), "denied"),
        ] {
            let selection = select_direnv(
                Some(&nested),
                ShellToolEnvConfig::default(),
                |_| Ok(()),
                |_| approval.clone(),
            );
            let Ok(DirenvSelection::Inherit(Some(notice))) = selection else {
                panic!("blocked .envrc must fall back to the inherited environment: {selection:?}");
            };
            assert!(
                notice.contains("direnv skipped") && notice.contains(state),
                "{notice}"
            );
            assert!(notice.contains(".envrc"), "{notice}");
            let closed = ShellToolEnvConfig {
                auto_fallback: ShellToolEnvAutoFallback::Error,
                ..ShellToolEnvConfig::default()
            };
            let error =
                select_direnv(Some(&nested), closed, |_| Ok(()), |_| approval.clone()).unwrap_err();
            assert!(error.contains(state), "{error}");
        }
        // Explicit direnv mode keeps direnv's own reporting and never consults approval.
        let required = ShellToolEnvConfig {
            mode: ShellToolEnvMode::Direnv,
            ..ShellToolEnvConfig::default()
        };
        assert_eq!(
            select_direnv(
                Some(&nested),
                required,
                |_| Ok(()),
                |_| panic!("not consulted")
            ),
            Ok(DirenvSelection::Use)
        );
        // The file was only inspected, not approved or changed.
        assert_eq!(std::fs::read_to_string(&envrc).unwrap(), "export SECRET=1");
    }

    /// Runs only where a `direnv` with `status --json` is installed; elsewhere the
    /// selection logic is covered by the injected-probe tests above.
    #[cfg(unix)]
    #[test]
    fn blocked_envrc_runs_command_in_requested_directory_with_inherited_environment() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dunce::canonicalize(dir.path()).unwrap();
        let envrc = workspace.join(".envrc");
        std::fs::write(&envrc, "export BCODE_BLOCKED_ENVRC_PROBE=loaded\n").unwrap();
        if direnv_probe::check(Some(&workspace)).is_err()
            || direnv_probe::rc_approval(&workspace)
                != direnv_probe::RcApproval::NotAllowed(envrc.clone())
        {
            eprintln!("skipped: no direnv reporting the fresh .envrc as not allowed");
            return;
        }
        let response = run_terminal_shell_command_with_config(
            unobserved(),
            &bcode_plugin_sdk::ServiceCancellation::default(),
            bcode_plugin_sdk::TransientProgressLimits::default(),
            "test-blocked-envrc",
            &ShellRunArguments {
                background: None,
                leave_running: None,
                env_mode: None,
                command: concat!(
                    "test -n \"$BCODE_BLOCKED_ENVRC_PROBE\" && v=loaded || v=unset; ",
                    "printf '%s|%s' \"$PWD\" \"$v\""
                )
                .to_string(),
                cwd: Some(workspace.clone()),
                timeout_ms: Some(10_000),
                columns: Some(200),
                rows: Some(24),
                format_commands: None,
            },
            json!({}),
            TerminalRunPaths {
                bcode_runtime: None,
                session_cwd: None,
                artifact_dir: None,
                inputs: None,
                primary_presentation: None,
            },
            Some(&ShellToolConfig::default()),
        );
        assert!(!response.is_error, "{}", response.output);
        let output: serde_json::Value = serde_json::from_str(&response.output).unwrap();
        assert_eq!(
            output["output"].as_str().unwrap().trim_end(),
            format!("{}|unset", workspace.display())
        );
        let notice = output["environment_notice"].as_str().unwrap();
        assert!(notice.contains("blocked"), "{notice}");
        assert_eq!(
            direnv_probe::rc_approval(&workspace),
            direnv_probe::RcApproval::NotAllowed(envrc),
            "the shell must never approve the .envrc"
        );
    }

    #[test]
    fn environment_notice_reaches_model_output_only_when_present() {
        let status = TerminalShellStatus {
            exit_code: 0,
            signal: None,
            success: true,
            timed_out: false,
            cancelled: false,
        };
        let output = LimitedOutput {
            text: "ok\n".to_owned(),
            original_bytes: 3,
            retained_bytes: 3,
            truncated: false,
        };
        let (encoded, full, _) = encode_terminal_output(&TerminalOutputEncoding {
            status: &status,
            environment_notice: Some("direnv skipped: .envrc is blocked (not allowed)"),
            ..test_encoding("pwd", &output, 4_000)
        })
        .unwrap();
        for text in [&encoded, &full] {
            let value: serde_json::Value = serde_json::from_str(text).unwrap();
            assert_eq!(
                value["environment_notice"],
                "direnv skipped: .envrc is blocked (not allowed)"
            );
            assert_eq!(value["output"], "ok\n");
        }
        let (encoded, _, _) =
            encode_terminal_output(&test_encoding("pwd", &output, 4_000)).unwrap();
        let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert!(value.get("environment_notice").is_none());
    }
}
