//! An application's tools for its conversations.
//!
//! The application describes each tool once ([`ToolSpec`]) and answers calls ([`Tools::call`]).
//! Calls arrive after Bcode's permission policy allowed them. A tool that needs the screen, or
//! the user's confirmation of a write, asks the application through [`Host`].

use std::future::Future;

use bcode_session_bridge::models::{
    HOST_CONFIRMED_PROTOCOL_VERSION, ToolDescriptor, ToolOutcome, ToolPolicy,
};
use bcode_session_bridge_assistant_models::{AssistantEvent, HostRequest};
use schemars::JsonSchema;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

/// Longest a read may take.
const READ_DEADLINE_MS: u32 = 2 * 60 * 1000;
/// Longest a write may take: it waits for the user.
const WRITE_DEADLINE_MS: u32 = 10 * 60 * 1000;
/// Most bytes of one result sent to the model.
const MAX_RESULT_BYTES: usize = 96 * 1024;

/// A failure the model reads.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ToolError {
    /// Stable code (`NOT_FOUND`, `DECLINED`).
    pub code: String,
    /// What went wrong.
    pub message: String,
}

impl ToolError {
    /// A failure with a stable `code`.
    #[must_use]
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
        }
    }
}

/// One tool, described once.
#[derive(Debug, Clone, Copy)]
pub struct ToolSpec {
    /// Name without the application's namespace.
    pub name: &'static str,
    /// What it does, for the model.
    pub description: &'static str,
    /// Whether it only reads. The application must confirm every call of any other tool with
    /// the user itself, because Bcode does not ask where the bridge knows host-confirmed tools
    /// (see [`descriptors`]).
    pub read_only: bool,
    /// Its input schema (see [`schema`]).
    pub schema: fn() -> Value,
}

/// The tools of an application. Cloning shares them.
pub trait Tools: Clone + Send + Sync + 'static {
    /// What the tools ask the application.
    type Query: std::fmt::Debug + Send + 'static;

    /// Every tool.
    fn specs(&self) -> Vec<ToolSpec>;

    /// Answer a call of the tool `name` (without the namespace). It is dropped when Bcode
    /// cancels it or its time is up (at most 2 minutes for a read and 10 for other tools,
    /// including waiting for the user). A result over 96 KiB is cut.
    fn call(
        &self,
        name: &str,
        arguments: Value,
    ) -> impl Future<Output = Result<Value, ToolError>> + Send;

    /// What the tools work on now (an environment, an account). New conversations record it,
    /// cut to 256 bytes; an empty value counts as `None`.
    fn context(&self) -> Option<String> {
        None
    }

    /// One line on the arguments of a call of `name` (without the namespace) for the panel,
    /// cut to 120 characters. `None` picks a telling one.
    fn summarize(&self, name: &str, arguments: &Value) -> Option<String> {
        let _ = (name, arguments);
        None
    }
}

/// A tool's line to the application. Cloning shares it.
#[derive(Debug)]
pub struct Host<Q>(mpsc::UnboundedSender<AssistantEvent<Q>>);

impl<Q> Clone for Host<Q> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<Q> Host<Q> {
    /// Ask through `events`.
    #[must_use]
    pub const fn new(events: mpsc::UnboundedSender<AssistantEvent<Q>>) -> Self {
        Self(events)
    }

    /// Ask the application and wait for its answer.
    ///
    /// # Errors
    ///
    /// * [`ToolError`] `UNAVAILABLE` when the application is gone or did not answer
    /// * [`ToolError`] `HOST` with the application's message when it refused
    pub async fn ask(&self, query: Q) -> Result<Value, ToolError> {
        let gone = || ToolError::new("UNAVAILABLE", "the application did not answer");
        let (reply, answer) = oneshot::channel();
        self.0
            .send(AssistantEvent::Host(HostRequest { query, reply }))
            .map_err(|_| gone())?;
        answer
            .await
            .map_err(|_| gone())?
            .map_err(|message| ToolError::new("HOST", message))
    }
}

/// The JSON Schema of `T`, a tool's input.
#[must_use]
pub fn schema<T: JsonSchema>() -> Value {
    serde_json::to_value(schemars::schema_for!(T))
        .unwrap_or_else(|_| serde_json::json!({ "type": "object" }))
}

/// Decode `arguments` as `I`, run `handler`, and encode its output.
///
/// # Errors
///
/// * [`ToolError`] `INVALID_ARGUMENTS` when the arguments do not decode
/// * [`ToolError`] `OUTPUT` when the output does not encode
/// * The handler's error
pub async fn run<I, O, F, Fut>(arguments: Value, handler: F) -> Result<Value, ToolError>
where
    I: DeserializeOwned,
    O: Serialize,
    F: FnOnce(I) -> Fut,
    Fut: Future<Output = Result<O, ToolError>>,
{
    let input = serde_json::from_value(arguments)
        .map_err(|error| ToolError::new("INVALID_ARGUMENTS", error.to_string()))?;
    let output = handler(input).await?;
    serde_json::to_value(output).map_err(|error| ToolError::new("OUTPUT", error.to_string()))
}

/// The descriptors of `specs` in the namespace `app`, for a bridge that negotiated `version`.
///
/// Writes are host-confirmed where the bridge knows that policy, so the user is asked once,
/// and mutating elsewhere.
#[must_use]
pub fn descriptors(app: &str, specs: &[ToolSpec], version: u32) -> Vec<ToolDescriptor> {
    let write = if version >= HOST_CONFIRMED_PROTOCOL_VERSION {
        ToolPolicy::HostConfirmed
    } else {
        ToolPolicy::Mutating
    };
    specs
        .iter()
        .map(|spec| {
            let (policy, max_duration_ms) = if spec.read_only {
                (ToolPolicy::ReadOnly, READ_DEADLINE_MS)
            } else {
                (write, WRITE_DEADLINE_MS)
            };
            ToolDescriptor {
                name: format!("{app}.{}", spec.name),
                description: spec.description.to_owned(),
                input_schema: (spec.schema)(),
                policy,
                max_duration_ms,
            }
        })
        .collect()
}

/// Answer one call Bcode sent.
pub(crate) async fn invoke<T: Tools>(
    tools: &T,
    app: &str,
    tool_name: &str,
    arguments: &str,
) -> ToolOutcome {
    let result = async {
        let name = tool_name
            .strip_prefix(app)
            .and_then(|rest| rest.strip_prefix('.'))
            .ok_or_else(|| {
                ToolError::new("UNKNOWN_TOOL", format!("{tool_name} is not a {app} tool"))
            })?;
        let arguments = match arguments.trim() {
            "" | "null" => serde_json::json!({}),
            text => serde_json::from_str(text)
                .map_err(|error| ToolError::new("INVALID_ARGUMENTS", error.to_string()))?,
        };
        tools.call(name, arguments).await
    }
    .await;
    match result {
        Ok(value) => {
            let content = match value {
                Value::String(text) => text,
                value => serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string()),
            };
            ToolOutcome::Completed {
                content: cap(content),
            }
        }
        Err(ToolError { code, message }) => ToolOutcome::Failed { code, message },
    }
}

/// Cut an over-long result, saying so.
fn cap(content: String) -> String {
    if content.len() <= MAX_RESULT_BYTES {
        return content;
    }
    let head = head_bytes(&content, MAX_RESULT_BYTES);
    format!("{head}\n… (result cut at {MAX_RESULT_BYTES} bytes; narrow the request or page)")
}

/// The first `max` bytes of `text`, at a character boundary.
#[must_use]
pub fn head_bytes(text: &str, max: usize) -> &str {
    &text[..text.floor_char_boundary(max)]
}

/// The last `max` bytes of `text`, at a character boundary.
#[must_use]
pub fn tail_bytes(text: &str, max: usize) -> &str {
    &text[text.ceil_char_boundary(text.len().saturating_sub(max))..]
}
