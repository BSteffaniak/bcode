#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Experiment: read-only code navigation tools answered by language servers.
//!
//! * `code_navigation.definition`, `code_navigation.references` and `code_navigation.diagnostics`.
//! * One server per language and project, shared by all sessions of a daemon, started by the first
//!   question that is permitted to and stopped when it is idle or needs too much memory.
//! * Not bundled with Bcode. `docs/code-navigation-evaluation.md` has the results.

mod connection;
mod navigator;
mod servers;
mod uri;

pub use navigator::{Answer, Navigator, Question, Target, Tool};

use bcode_model_provider_runtime::RetainedRuntime;
use bcode_plugin_sdk::prelude::*;
use bcode_plugin_sdk::{ToolPolicyOperation, ToolPolicyPreparation};
use bcode_tool::{
    ToolDefinition, ToolInvocationRequest, ToolInvocationResponse, ToolList, ToolPreparationRequest,
};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const PLUGIN_ID: &str = "bcode.code-navigation";

/// The plugin's configuration, `[code_navigation]`.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Whether rust-analyzer may run the project's build scripts and procedural macros. Without
    /// them it does not see generated code.
    pub run_project_code: bool,
    /// Longest time one question waits, for the start of a server and its answer together.
    pub wait_seconds: u64,
    /// A server that nobody asked for this long is stopped.
    pub idle_seconds: u64,
    /// Most servers at the same time. The least recently used one makes room.
    pub max_servers: usize,
    /// A server that occupies more is stopped.
    pub max_memory_mib: u64,
    /// More settings for rust-analyzer, by the top-level names in its manual. They replace this
    /// plugin's own settings of the same name.
    pub rust_analyzer: Value,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            run_project_code: false,
            wait_seconds: 30,
            idle_seconds: 600,
            max_servers: 2,
            max_memory_mib: 4096,
            rust_analyzer: Value::Null,
        }
    }
}

/// Code navigation plugin.
#[derive(Default)]
pub struct CodeNavigationPlugin {
    runtime: RetainedRuntime,
    navigator: Arc<Navigator>,
}

impl Plugin for CodeNavigationPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn bcode_tool::contract::v2::Tool>();
    }

    async fn deactivate(&self, _cx: &mut author::Deactivation) -> author::Result<()> {
        let navigator = Arc::clone(&self.navigator);
        if let Ok(runtime) = self.runtime.get() {
            let _ = runtime.execute(async move { navigator.stop() }).await;
        }
        self.runtime
            .release(Duration::from_secs(5))
            .await
            .map_err(|error| author::Error::failed(error.to_string()))
    }
}

/// What preparation found out, for the invocation that was permitted with it.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Prepared {
    target: Target,
    may_start: bool,
}

impl bcode_tool::contract::v2::Tool for CodeNavigationPlugin {
    fn list_tools(&self, _cx: &Call) -> impl Future<Output = author::Result<ToolList>> + Send {
        std::future::ready(Ok(ToolList::with_runtime_stable_discovery(
            Tool::ALL.map(definition).to_vec(),
            |_tool| bcode_tool::ToolDiscoveryPolicy::new(true),
        )))
    }

    fn prepare_tool(
        &self,
        _cx: &Call,
        request: ToolPreparationRequest,
    ) -> impl Future<Output = author::Result<bcode_tool::ToolPreparationResponse>> + Send {
        let prepared = prepare_tool(&request, Tool::ALL.map(definition), |request, _| {
            prepare(&self.navigator, request)
        });
        std::future::ready(prepared.map_err(author::Error::from))
    }

    async fn invoke_tool(
        &self,
        cx: &Call,
        request: ToolInvocationRequest,
        events: bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink<bcode_tool::ToolEvent>,
        _cancellation: bmux_plugin_sdk::ServiceCancellation,
    ) -> author::Result<ToolInvocationResponse> {
        let context = tool_service::invocation_context(
            cx,
            PLUGIN_ID,
            ServiceEventEmitter::from_tool_events(events),
        )?;
        let answer = self.answer(&context, request).await;
        Ok(answer.map_or_else(
            |error| response(error, true),
            |answer| response(answer.text, answer.is_error),
        ))
    }
}

impl CodeNavigationPlugin {
    async fn answer(
        &self,
        context: &NativeServiceContext,
        request: ToolInvocationRequest,
    ) -> Result<Answer, String> {
        let tool = Tool::named(&request.name).ok_or("unknown code navigation tool")?;
        let settings: Settings = context
            .config
            .typed_or_default()
            .map_err(|error| format!("invalid [code_navigation] configuration: {error}"))?;
        let question = question(&request.arguments)?;
        let prepared: Prepared = serde_json::from_value(request.preparation_descriptor)
            .map_err(|error| format!("the call was not prepared: {error}"))?;
        let runtime = self.runtime.get().map_err(|error| error.to_string())?;
        let navigator = Arc::clone(&self.navigator);
        let work = runtime.execute(async move {
            navigator
                .ask(
                    tool,
                    &prepared.target,
                    &question,
                    &settings,
                    prepared.may_start,
                )
                .await
        });
        let mut work = std::pin::pin!(work);
        let mut cancelled = std::pin::pin!(context.cancellation.cancelled());
        std::future::poll_fn(|cx| {
            if cancelled.as_mut().poll(cx).is_ready() {
                return std::task::Poll::Ready(Err("cancelled".to_owned()));
            }
            work.as_mut()
                .poll(cx)
                .map(|answer| answer.map_err(|error| error.to_string()))
        })
        .await
    }
}

const fn response(output: String, is_error: bool) -> ToolInvocationResponse {
    ToolInvocationResponse {
        output,
        is_error,
        content: Vec::new(),
        full_output: None,
        result: None,
    }
}

fn question(arguments: &Value) -> Result<Question, String> {
    serde_json::from_value(arguments.clone()).map_err(|error| format!("invalid arguments: {error}"))
}

/// The policy facts of a call. Asking a running server only reads. Starting one runs a program
/// that reads the whole project and may run code of it, so that asks like any other effect.
fn prepare(
    navigator: &Navigator,
    request: &ToolPreparationRequest,
) -> Result<ToolPolicyPreparation, String> {
    let workspace = workspace(request)?;
    let question = question(&request.invocation.arguments)?;
    let target = Navigator::target(&workspace, &question)?;
    let read = ToolPolicyOperation::Read {
        paths: vec![
            target.file.display().to_string(),
            target.project.display().to_string(),
        ],
    };
    let may_start = !navigator.is_running(&target);
    let preparation = if may_start {
        let operations = vec![read, ToolPolicyOperation::Mutating];
        ToolPolicyPreparation::new(true, ToolPolicyOperation::Compound { operations }).with_summary(
            format!(
                "Starts {} in {}. It reads the whole project and can run programs of it.",
                Navigator::server_name(&target),
                target.project.display()
            ),
        )
    } else {
        ToolPolicyPreparation::new(false, read)
    };
    serde_json::to_value(Prepared { target, may_start })
        .map(|prepared| preparation.with_descriptor(prepared))
        .map_err(|error| error.to_string())
}

fn workspace(request: &ToolPreparationRequest) -> Result<PathBuf, String> {
    let mut entries = request
        .host_context
        .iter()
        .filter(|entry| entry.schema == bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA);
    let (Some(entry), None) = (entries.next(), entries.next()) else {
        return Err("code navigation needs exactly one workspace".to_owned());
    };
    if entry.schema_version != bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION {
        return Err("unsupported version of the workspace context".to_owned());
    }
    entry
        .payload
        .get("working_directory")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| "the workspace has no absolute directory".to_owned())
}

fn definition(tool: Tool) -> ToolDefinition {
    let path = json!({"type": "string", "description": "Rust, TypeScript or JavaScript file in the workspace."});
    let line =
        json!({"type": "integer", "minimum": 1, "description": "Line where the symbol stands."});
    let symbol =
        json!({"type": "string", "description": "The name to look up, as written on that line."});
    let max_results = json!({"type": "integer", "minimum": 1, "maximum": 500, "description": "Most results listed. Defaults to 100; the rest is counted by file."});
    let (description, properties, required) = match tool {
        Tool::Definition => (
            "Find where the symbol on a line is defined, by its type and not by its name. Use it for names that many types share; for a unique name, search the text.",
            json!({"path": path, "line": line, "symbol": symbol}),
            json!(["path", "line", "symbol"]),
        ),
        Tool::References => (
            "List the uses of exactly the function, method, field, variant or type on a line. Use it when text search finds too many others of the same name. Does not see comments, documents, configuration, or code of other platforms and features.",
            json!({"path": path, "line": line, "symbol": symbol, "max_results": max_results}),
            json!(["path", "line", "symbol"]),
        ),
        Tool::Diagnostics => (
            "Problems a language server sees in one file, without a build. It misses many compiler errors.",
            json!({"path": path, "max_results": max_results}),
            json!(["path"]),
        ),
    };
    ToolDefinition {
        name: tool.name().to_owned(),
        description: description.to_owned(),
        input_schema: json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false,
        }),
    }
}

bcode_plugin_sdk::declared_plugin!(
    CodeNavigationPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [(
        bcode_tool::contract::SERVICE_DESCRIPTOR,
        bcode_tool::bpdl::SERVICE_PACKAGES
    )],
);

#[cfg(test)]
mod tests {
    use super::*;

    fn request(workspace: &std::path::Path, tool: Tool, path: &str) -> ToolPreparationRequest {
        ToolPreparationRequest {
            invocation: bcode_tool::ToolInvocationDescriptor {
                invocation_id: "call".to_owned(),
                tool_name: tool.name().to_owned(),
                arguments: json!({"path": path, "line": 1, "symbol": "main"}),
            },
            host_context: vec![bcode_tool::ToolHostContextEntry {
                schema: bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA.to_owned(),
                schema_version: bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION,
                payload: json!({"working_directory": workspace}),
            }],
        }
    }

    #[test]
    fn a_question_that_starts_a_server_needs_permission_for_more_than_reading() {
        let directory = tempfile::tempdir().expect("directory");
        let workspace = directory.path().canonicalize().expect("workspace");
        std::fs::write(workspace.join("main.rs"), "fn main() {}").expect("file");
        let navigator = Navigator::default();
        for tool in Tool::ALL {
            let policy =
                prepare(&navigator, &request(&workspace, tool, "main.rs")).expect("preparation");
            assert!(policy.requires_permission);
            let ToolPolicyOperation::Compound { operations } = policy.operation else {
                panic!("not a compound operation");
            };
            assert!(operations.contains(&ToolPolicyOperation::Mutating));
            let summary = policy.summary.expect("summary");
            assert!(summary.starts_with("Starts rust-analyzer in"), "{summary}");
        }
        let outside = request(&workspace, Tool::References, "../other.rs");
        assert!(prepare(&navigator, &outside).is_err());
    }

    #[test]
    fn a_question_permitted_for_a_running_server_does_not_start_one() {
        let directory = tempfile::tempdir().expect("directory");
        let workspace = directory.path();
        std::fs::write(workspace.join("main.rs"), "fn main() {}").expect("file");
        let question = Question {
            path: "main.rs".into(),
            line: Some(1),
            symbol: Some("main".into()),
            max_results: None,
        };
        let navigator = Navigator::default();
        let target = Navigator::target(workspace, &question).expect("target");
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let answer = runtime.block_on(navigator.ask(
            Tool::References,
            &target,
            &question,
            &Settings::default(),
            false,
        ));
        assert!(answer.is_error && !answer.complete);
        assert!(answer.text.contains("ask again"), "{}", answer.text);
        assert!(!navigator.is_running(&target));
    }

    #[test]
    fn the_plugin_declaration_is_valid() {
        let _ = plugin_definition();
    }
}
