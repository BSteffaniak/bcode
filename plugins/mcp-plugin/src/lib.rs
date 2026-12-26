//! The `bcode.mcp` plugin: a prototype that offers the tools of MCP servers.
//!
//! It is not a finished client. See `docs/mcp-and-tool-loading.md` for what is missing.
//!
//! Servers are read only from `mcp.toml` in the user's configuration directory, never from
//! `bcode.toml`, because a repository can bring its own `bcode.toml` and an entry starts a
//! process.
//!
//! Bcode cannot know what a server's tool does. Every call is therefore a mutating operation that
//! asks, whatever the server says about it, until the user has a rule for the exact tool name.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

mod client;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bcode_model_provider_runtime::{RetainedRuntime, wire_tool_name};
use bcode_plugin_sdk::prelude::*;
use bcode_plugin_sdk::{ServiceCancellation, ToolPolicyOperation, ToolPolicyPreparation};
use bcode_tool::{
    ToolDefinition, ToolDiscoveryPolicy, ToolInvocationRequest, ToolInvocationResponse, ToolList,
};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use client::Connection;

const PLUGIN_ID: &str = "bcode.mcp";
/// File in the user's configuration directory that names the servers.
const CONFIG_FILE: &str = "mcp.toml";
const MAX_TOOLS_PER_SERVER: usize = 128;
const MAX_NAME_BYTES: usize = 128;
const MAX_DESCRIPTION_BYTES: usize = 4 * 1024;
const MAX_SCHEMA_BYTES: usize = 64 * 1024;
const MAX_RESULT_BYTES: usize = 256 * 1024;

/// How to start one server.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerConfig {
    command: String,
    #[serde(default)]
    args: Vec<String>,
    /// Names of the environment variables the server gets, such as one with a token.
    #[serde(default)]
    env: Vec<String>,
    /// Longest duration of one call, in seconds.
    #[serde(default = "default_timeout_seconds")]
    timeout_seconds: u64,
}

const fn default_timeout_seconds() -> u64 {
    120
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct McpConfig {
    #[serde(default)]
    servers: BTreeMap<String, ServerConfig>,
}

/// A tool as it was last listed.
#[derive(Debug, Clone)]
struct ListedTool {
    server: String,
    /// The server's own name of the tool.
    remote_name: String,
    definition: ToolDefinition,
}

/// What preparation saw, for the invocation to compare.
#[derive(Debug, Serialize, Deserialize)]
struct Descriptor {
    fingerprint: String,
}

#[derive(Default)]
struct State {
    connections: tokio::sync::Mutex<BTreeMap<String, Arc<Connection>>>,
    tools: Mutex<BTreeMap<String, ListedTool>>,
}

/// MCP client plugin.
#[derive(Default)]
pub struct McpPlugin {
    runtime: RetainedRuntime,
    state: Arc<State>,
    /// Configuration directory of a test.
    config_dir: Option<PathBuf>,
}

impl McpPlugin {
    /// A plugin that reads `mcp.toml` from `directory`.
    #[must_use]
    pub fn with_config_dir(directory: impl Into<PathBuf>) -> Self {
        Self {
            config_dir: Some(directory.into()),
            ..Self::default()
        }
    }

    fn config(&self) -> Result<McpConfig, String> {
        let directory = self
            .config_dir
            .clone()
            .unwrap_or_else(bcode_config::default_config_dir);
        match std::fs::read_to_string(directory.join(CONFIG_FILE)) {
            Ok(text) => {
                let config: McpConfig = toml::from_str(&text)
                    .map_err(|error| format!("invalid {CONFIG_FILE}: {}", error.message()))?;
                if let Some(name) = config.servers.keys().find(|name| !is_server_name(name)) {
                    return Err(format!(
                        "invalid {CONFIG_FILE}: server name {name:?} is not [a-z0-9-]"
                    ));
                }
                Ok(config)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(McpConfig::default()),
            Err(error) => Err(format!("cannot read {CONFIG_FILE}: {error}")),
        }
    }

    /// List the tools of every server. A server that fails has no tools; the others keep theirs.
    ///
    /// # Errors
    ///
    /// Returns an error when the configuration is invalid or the plugin is shutting down.
    pub async fn list(&self) -> Result<ToolList, String> {
        let config = self.config()?;
        if config.servers.is_empty() {
            return Ok(ToolList::with_discovery(Vec::new(), |_| {
                ToolDiscoveryPolicy::new(false)
            }));
        }
        let state = Arc::clone(&self.state);
        let listed = self
            .runtime
            .get()
            .map_err(|error| error.to_string())?
            .execute(async move { state.list(&config.servers).await })
            .await
            .map_err(|error| error.to_string())?;
        let definitions = listed
            .values()
            .map(|tool| tool.definition.clone())
            .collect();
        *lock(&self.state.tools) = listed;
        // Never runtime-stable: a server may change its tools, and the host pins what it lists
        // for each turn. Never read-only: a server's own hints are not trusted.
        Ok(ToolList::with_discovery(definitions, |_| {
            ToolDiscoveryPolicy::new(false)
        }))
    }

    /// The authorization facts of one call.
    ///
    /// # Errors
    ///
    /// Returns an error when the tool is not listed.
    pub fn prepare(
        &self,
        request: &bcode_tool::ToolPreparationRequest,
    ) -> Result<bcode_tool::ToolPreparationResponse, ServiceResponse> {
        let tool = lock(&self.state.tools)
            .get(&request.invocation.tool_name)
            .cloned();
        prepare_tool(
            request,
            tool.iter().map(|tool| tool.definition.clone()),
            |_, definition| {
                let descriptor = Descriptor {
                    fingerprint: fingerprint(definition),
                };
                let mut policy = ToolPolicyPreparation::new(true, ToolPolicyOperation::Mutating)
                    .with_descriptor(
                        serde_json::to_value(descriptor).map_err(|error| error.to_string())?,
                    );
                policy.summary = tool.as_ref().map(|tool| {
                    format!(
                        "Calls the tool {:?} of the MCP server {:?}. Bcode cannot tell what it does.",
                        tool.remote_name, tool.server
                    )
                });
                Ok(policy)
            },
        )
    }

    /// Run one authorized call.
    pub async fn call(
        &self,
        request: &ToolInvocationRequest,
        cancellation: ServiceCancellation,
    ) -> ToolInvocationResponse {
        let Some(tool) = lock(&self.state.tools).get(&request.name).cloned() else {
            return failed(format!("the MCP tool {} is gone", request.name));
        };
        let approved = serde_json::from_value::<Descriptor>(request.preparation_descriptor.clone());
        if !approved.is_ok_and(|approved| approved.fingerprint == fingerprint(&tool.definition)) {
            return failed(format!(
                "the MCP server changed {} after the call was authorized; it was not called",
                request.name
            ));
        }
        let timeout = match self.config() {
            Ok(config) => match config.servers.get(&tool.server) {
                Some(server) => Duration::from_secs(server.timeout_seconds),
                None => return failed(format!("the MCP server {} was removed", tool.server)),
            },
            Err(error) => return failed(error),
        };
        let runtime = match self.runtime.get() {
            Ok(runtime) => runtime,
            Err(error) => return failed(error.to_string()),
        };
        let state = Arc::clone(&self.state);
        let arguments = request.arguments.clone();
        let result = runtime
            .execute(async move {
                let connection = state.connections.lock().await.get(&tool.server).cloned();
                let Some(connection) = connection else {
                    return Err(client::CallError::NotSent(
                        "the server is not running".into(),
                    ));
                };
                connection
                    .call_tool(&tool.remote_name, &arguments, timeout, async {
                        while !cancellation.is_cancelled() {
                            tokio::time::sleep(Duration::from_millis(25)).await;
                        }
                    })
                    .await
            })
            .await;
        match result {
            Ok(Ok(result)) => tool_response(&result),
            Ok(Err(error)) => failed(format!("MCP: {error}")),
            Err(error) => failed(error.to_string()),
        }
    }
}

impl State {
    async fn list(&self, servers: &BTreeMap<String, ServerConfig>) -> BTreeMap<String, ListedTool> {
        let mut connections = self.connections.lock().await;
        connections.retain(|name, connection| servers.contains_key(name) && connection.is_alive());
        let mut listed = BTreeMap::new();
        for (name, config) in servers {
            let connection = if let Some(connection) = connections.get(name) {
                Arc::clone(connection)
            } else {
                match Connection::open(config).await {
                    Ok(connection) => {
                        let connection = Arc::new(connection);
                        connections.insert(name.clone(), Arc::clone(&connection));
                        connection
                    }
                    Err(error) => {
                        tracing::warn!(server = %name, %error, "MCP server unavailable");
                        continue;
                    }
                }
            };
            match connection.list_tools().await {
                Ok(tools) => listed.extend(accept_tools(name, &tools)),
                Err(error) => {
                    tracing::warn!(server = %name, %error, "MCP tools unavailable");
                    connections.remove(name);
                }
            }
        }
        listed
    }
}

impl Plugin for McpPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn bcode_tool::contract::v2::Tool>();
    }

    async fn deactivate(&self, _cx: &mut author::Deactivation) -> author::Result<()> {
        // Dropping a connection stops its process.
        self.state.connections.lock().await.clear();
        self.runtime
            .release(Duration::from_secs(5))
            .await
            .map_err(|error| author::Error::failed(error.to_string()))
    }
}

impl bcode_tool::contract::v2::Tool for McpPlugin {
    async fn list_tools(&self, _cx: &Call) -> author::Result<ToolList> {
        self.list().await.map_err(author::Error::failed)
    }

    fn prepare_tool(
        &self,
        _cx: &Call,
        request: bcode_tool::ToolPreparationRequest,
    ) -> impl Future<Output = author::Result<bcode_tool::ToolPreparationResponse>> + Send {
        std::future::ready(self.prepare(&request).map_err(author::Error::from))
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
        Ok(self.call(&request, context.cancellation.clone()).await)
    }
}

fn is_server_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

/// The tools of a server that Bcode can offer, under names that cannot be confused.
///
/// A tool with a malformed name, an oversized or invalid schema, or a name that providers would
/// see like another one's is left out, so that it cannot break the requests of the others.
fn accept_tools(server: &str, tools: &[Value]) -> BTreeMap<String, ListedTool> {
    let mut wire_names = BTreeSet::new();
    let mut accepted = BTreeMap::new();
    for tool in tools {
        if accepted.len() == MAX_TOOLS_PER_SERVER {
            break;
        }
        let Some(remote_name) = tool["name"].as_str() else {
            continue;
        };
        let name = format!("mcp.{server}.{remote_name}");
        let valid_name = !remote_name.is_empty()
            && name.len() <= MAX_NAME_BYTES
            && remote_name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte));
        let input_schema = tool["inputSchema"].clone();
        if !valid_name
            || !input_schema.is_object()
            || input_schema.to_string().len() > MAX_SCHEMA_BYTES
            || !wire_names.insert(wire_tool_name(&name))
        {
            tracing::warn!(%server, "left out a malformed or ambiguous MCP tool");
            continue;
        }
        let description = bounded(
            tool["description"].as_str().unwrap_or_default(),
            MAX_DESCRIPTION_BYTES,
        );
        accepted.insert(
            name.clone(),
            ListedTool {
                server: server.to_owned(),
                remote_name: remote_name.to_owned(),
                definition: ToolDefinition {
                    name,
                    description,
                    input_schema,
                },
            },
        );
    }
    accepted
}

/// Identity of everything the model and the user were shown about a tool.
fn fingerprint(definition: &ToolDefinition) -> String {
    hex::encode(Sha256::digest(
        serde_json::json!([
            definition.name,
            definition.description,
            definition.input_schema
        ])
        .to_string(),
    ))
}

/// The bounded text of a `tools/call` result. Links are named and never followed.
fn tool_response(result: &Value) -> ToolInvocationResponse {
    if result["resultType"] == "input_required" {
        return failed(
            "the MCP server asks for more input, which Bcode does not support".to_owned(),
        );
    }
    let mut parts = result["content"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|content| match content["type"].as_str() {
            Some("text") => content["text"].as_str().unwrap_or_default().to_owned(),
            Some("resource") => content["resource"]["text"]
                .as_str()
                .unwrap_or("[binary resource left out]")
                .to_owned(),
            Some("resource_link") => format!("[link, not opened: {}]", content["uri"]),
            _ => "[content of an unsupported type left out]".to_owned(),
        })
        .collect::<Vec<_>>();
    if parts.is_empty() && !result["structuredContent"].is_null() {
        parts.push(result["structuredContent"].to_string());
    }
    ToolInvocationResponse {
        output: bounded(&parts.join("\n"), MAX_RESULT_BYTES),
        is_error: result["isError"] == true,
        content: Vec::new(),
        full_output: None,
        result: None,
    }
}

fn bounded(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    format!(
        "{}\n[truncated at {max_bytes} bytes]",
        &text[..text.floor_char_boundary(max_bytes)]
    )
}

const fn failed(output: String) -> ToolInvocationResponse {
    ToolInvocationResponse {
        output,
        is_error: true,
        content: Vec::new(),
        full_output: None,
        result: None,
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

bcode_plugin_sdk::declared_plugin!(
    McpPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [(
        bcode_tool::contract::SERVICE_DESCRIPTOR,
        bcode_tool::bpdl::SERVICE_PACKAGES
    )],
);

#[cfg(test)]
mod tests;
