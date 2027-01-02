use bcode_model_provider_runtime::RetainedRuntime;
use bcode_plugin_sdk::InvocationHostPort;
use bcode_plugin_sdk::definition::invocation_services::{Artifact, ArtifactOutcome};
use bcode_plugin_sdk::path::display;
use bcode_plugin_sdk::prelude::*;
use bcode_tool::{
    ImageMetadata, ImageRefContent, TOOL_ARTIFACT_OUTPUT_LINES_KEY, ToolArtifact, ToolDefinition,
    ToolInvocationLifecycleEvent, ToolInvocationLifecycleStage, ToolInvocationRequest,
    ToolInvocationResponse, ToolInvocationResult, ToolList, ToolResultContent,
};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};
use text_search::{GrepMatch, GrepRequest, GrepResponse};

#[cfg(unix)]
use std::os::unix::process::CommandExt;

const DEFAULT_SEARCH_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_FIND_MAX_RESULTS: usize = 1_000;
const DEFAULT_LIST_MAX_ENTRIES: usize = 1_000;
#[cfg(unix)]
const TERMINATION_GRACE_MS: u64 = 500;
const DEFAULT_READ_MAX_LINES: usize = 1_000;
const DEFAULT_READ_MAX_BYTES: usize = 256 * 1024;
const DEFAULT_ARTIFACT_READ_MAX_BYTES: usize = 64 * 1024;
const DEFAULT_ARTIFACT_GREP_MAX_MATCHES: usize = 100;
const FILESYSTEM_PLUGIN_ID: &str = "bcode.filesystem";
const FILESYSTEM_REQUEST_SCHEMA: &str = "bcode.filesystem.request";

/// The filesystem plugin with composer path search budgets measured on `C`.
#[derive(Default)]
pub struct FilesystemPluginOn<C> {
    clock: Arc<C>,
    /// Path searches walk directories here, not on the host's executor.
    runtime: RetainedRuntime,
}

/// The filesystem plugin.
pub type FilesystemPlugin = FilesystemPluginOn<path_search::SystemClock>;

impl<C: path_search::SearchClock + Default + 'static> Plugin for FilesystemPluginOn<C> {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn bcode_tool::contract::v2::Tool>()
            .provide::<dyn bcode_filesystem_models::contract::v1::FilesystemPaths>();
    }

    async fn deactivate(&self, _cx: &mut author::Deactivation) -> author::Result<()> {
        self.runtime
            .release(Duration::from_secs(5))
            .await
            .map_err(|error| author::Error::failed(error.to_string()))
    }
}

/// The filesystem tools. Each invocation runs with the host-resolved product context of its
/// call: the same authorization, workspace grants and confinement as every packaging.
impl<C: path_search::SearchClock + Default + 'static> bcode_tool::contract::v2::Tool
    for FilesystemPluginOn<C>
{
    fn list_tools(&self, _cx: &Call) -> impl Future<Output = author::Result<ToolList>> + Send {
        std::future::ready(Ok(list_tools()))
    }

    fn prepare_tool(
        &self,
        _cx: &Call,
        request: bcode_tool::ToolPreparationRequest,
    ) -> impl Future<Output = author::Result<bcode_tool::ToolPreparationResponse>> + Send {
        std::future::ready(
            prepare_tool(&request, tool_definitions(), filesystem_policy_operation)
                .map_err(author::Error::from),
        )
    }

    async fn invoke_tool(
        &self,
        cx: &Call,
        request: ToolInvocationRequest,
        events: bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink<bcode_tool::ToolEvent>,
        _cancellation: bmux_plugin_sdk::ServiceCancellation,
    ) -> author::Result<ToolInvocationResponse> {
        let context = product_invocation(cx)?;
        Ok(invoke_tool(&context, &events, &request).await)
    }
}

/// Composer path search, authorized by the host for the invocation's workspace.
impl<C: path_search::SearchClock + Default + 'static>
    bcode_filesystem_models::contract::v1::FilesystemPaths for FilesystemPluginOn<C>
{
    async fn search_paths(
        &self,
        cx: &Call,
        request: bcode_filesystem_models::SearchPathsInput,
    ) -> author::Result<bcode_filesystem_models::SearchPathsOutput> {
        let context = product_invocation(cx)?;
        let (host, cancellation) = (context.host, context.cancellation);
        let clock = Arc::clone(&self.clock);
        Ok(path_search::serve_search(&host, &cancellation, &self.runtime, request, clock).await)
    }
}

struct ProgressReporter {
    events: ToolEventSink,
    tool_call_id: String,
    sequence: u64,
    next_visited_report: usize,
}

fn progress_lifecycle_event(
    invocation_id: &str,
    sequence: u64,
    message: String,
) -> ToolInvocationLifecycleEvent {
    ToolInvocationLifecycleEvent {
        invocation_id: invocation_id.to_owned(),
        sequence,
        stage: ToolInvocationLifecycleStage::Progress,
        message: Some(message),
        metadata: serde_json::Value::Null,
    }
}

impl ProgressReporter {
    const fn new(events: ToolEventSink, tool_call_id: String) -> Self {
        Self {
            events,
            tool_call_id,
            sequence: 0,
            next_visited_report: 250,
        }
    }

    async fn emit(&mut self, message: impl Into<String>) {
        self.sequence = self.sequence.saturating_add(1);
        let event = progress_lifecycle_event(&self.tool_call_id, self.sequence, message.into());
        let _ =
            tool_events::send(&self.events, &bcode_tool::TypedToolEvent::Lifecycle(event)).await;
    }

    async fn maybe_visited(&mut self, kind: &str, visited_entries: usize) {
        if visited_entries >= self.next_visited_report {
            self.emit(format!("{kind}: visited {visited_entries} entries"))
                .await;
            self.next_visited_report = self.next_visited_report.saturating_add(250);
        }
    }
}

#[derive(Debug, Deserialize)]
struct ReadRequest {
    path: PathBuf,
    #[serde(default)]
    offset: Option<usize>,
    /// Bytes to skip in the first returned line, to continue inside a long line.
    #[serde(default)]
    line_offset_bytes: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct WriteRequest {
    path: PathBuf,
    contents: String,
}

#[derive(Debug, Deserialize)]
struct EditRequest {
    path: PathBuf,
    old_text: String,
    new_text: String,
}

#[derive(Debug, Deserialize)]
struct ExistsRequest {
    path: PathBuf,
}

#[derive(Debug, Deserialize)]
struct ListRequest {
    path: PathBuf,
    #[serde(default)]
    recursive: bool,
    #[serde(default)]
    max_entries: Option<usize>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[derive(Debug, Serialize)]
struct ListEntry {
    path: String,
    /// `file`, `directory`, `other`, or `broken` for an entry such as a dangling symlink.
    kind: String,
    /// Why the entry is broken or its directory could not be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Serialize)]
struct ListResponse {
    entries: Vec<ListEntry>,
    backend: String,
    timed_out: bool,
    partial: bool,
    visited_entries: usize,
    /// How many entries were left out, by reason: `denied` is by the permission rules.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    skipped: BTreeMap<&'static str, usize>,
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FindRequest {
    path: PathBuf,
    pattern: String,
    /// Also search ignored entries and the contents of `.git`.
    #[serde(default)]
    include_ignored: bool,
    #[serde(default)]
    max_results: Option<usize>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[derive(Debug, Serialize)]
struct FindResponse {
    paths: Vec<String>,
    backend: String,
    timed_out: bool,
    partial: bool,
    visited_entries: usize,
    /// How many matches were left out, by reason: `denied` is by the permission rules.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    skipped: BTreeMap<&'static str, usize>,
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ArtifactMetadataRequest {
    path: PathBuf,
}

#[derive(Debug, Serialize)]
struct ArtifactMetadataResponse {
    path: String,
    exists: bool,
    kind: String,
    byte_len: Option<u64>,
    content_type: Option<String>,
    complete: Option<bool>,
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ArtifactReadRequest {
    path: PathBuf,
    #[serde(default)]
    offset_bytes: Option<u64>,
    #[serde(default)]
    max_bytes: Option<usize>,
    #[serde(default)]
    from_end: bool,
}

#[derive(Debug, Serialize)]
struct ArtifactReadResponse {
    path: String,
    offset_bytes: u64,
    returned_bytes: usize,
    total_bytes: u64,
    from_end: bool,
    truncated: bool,
    contents: String,
}

#[derive(Debug, Default, Deserialize)]
// The switches are independent of each other and named by the tool schema.
#[allow(clippy::struct_excessive_bools)]
struct ArtifactGrepRequest {
    path: PathBuf,
    #[serde(default)]
    pattern: Option<String>,
    #[serde(default)]
    patterns: Vec<String>,
    #[serde(default)]
    regex: bool,
    #[serde(default)]
    ignore_case: bool,
    #[serde(default)]
    smart_case: bool,
    #[serde(default)]
    whole_word: bool,
    #[serde(default)]
    context: Option<usize>,
    #[serde(default)]
    before_context: Option<usize>,
    #[serde(default)]
    after_context: Option<usize>,
    #[serde(default)]
    max_matches: Option<usize>,
    #[serde(default)]
    max_bytes: Option<usize>,
    #[serde(default)]
    max_line_bytes: Option<usize>,
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[derive(Debug, Serialize)]
struct ArtifactGrepResponse {
    path: String,
    matches: Vec<GrepMatch>,
    total_bytes: u64,
    partial: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    next: Option<String>,
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct StatRequest {
    path: PathBuf,
}

#[derive(Debug, Serialize)]
struct StatResponse {
    exists: bool,
    kind: String,
    len: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct FilesystemPreparationDescriptor {
    #[serde(default)]
    workspace_root: Option<PathBuf>,
    #[serde(default)]
    path: Option<PathBuf>,
}

fn filesystem_workspace_root(
    request: &bcode_tool::ToolPreparationRequest,
) -> Result<Option<PathBuf>, String> {
    let mut matching = request
        .host_context
        .iter()
        .filter(|entry| entry.schema == bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA);
    let Some(entry) = matching.next() else {
        return Ok(None);
    };
    if matching.next().is_some() {
        return Err("duplicate Filesystem workspace host context".to_owned());
    }
    if entry.schema_version != bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION {
        return Err(format!(
            "unsupported Filesystem workspace host context version {}; expected {}",
            entry.schema_version,
            bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION
        ));
    }
    let root = entry
        .payload
        .get("working_directory")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            "Filesystem workspace host context working_directory is missing".to_owned()
        })?;
    let root = PathBuf::from(root);
    if !root.is_absolute() {
        return Err("Filesystem workspace working directory must be absolute".to_owned());
    }
    Ok(Some(root))
}

/// The directory of the session's saved artifacts.
fn session_artifact_root(request: &bcode_tool::ToolPreparationRequest) -> Result<PathBuf, String> {
    let mut matching = request
        .host_context
        .iter()
        .filter(|entry| entry.schema == bcode_tool::TOOL_ARTIFACT_CONTEXT_SCHEMA);
    let (Some(entry), None) = (matching.next(), matching.next()) else {
        return Err("artifact tools need exactly one artifact host context".to_owned());
    };
    if entry.schema_version != bcode_tool::TOOL_ARTIFACT_CONTEXT_SCHEMA_VERSION {
        return Err(format!(
            "unsupported Filesystem artifact host context version {}; expected {}",
            entry.schema_version,
            bcode_tool::TOOL_ARTIFACT_CONTEXT_SCHEMA_VERSION
        ));
    }
    entry
        .payload
        .get("root")
        .and_then(serde_json::Value::as_str)
        .map(PathBuf::from)
        .filter(|root| root.is_absolute())
        .ok_or_else(|| "Filesystem artifact host context has no absolute root".to_owned())
}

/// The real place of the artifact at `path`, which must be one of the session's own.
///
/// A missing artifact resolves through its directory.
fn session_artifact_path(root: &Path, path: &Path) -> Result<PathBuf, String> {
    let resolved = match path.canonicalize() {
        // A link that leads nowhere has no real place.
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound && path.symlink_metadata().is_err() =>
        {
            path.parent()
                .zip(path.file_name())
                .and_then(|(parent, name)| Some(parent.canonicalize().ok()?.join(name)))
        }
        resolved => resolved.ok(),
    };
    resolved
        .zip(root.canonicalize().ok())
        .filter(|(path, root)| path.starts_with(root))
        .map(|(path, _)| path)
        .ok_or_else(|| {
            format!(
                "`{}` is not a saved artifact of this session; use filesystem.read for other files",
                path.display()
            )
        })
}

fn filesystem_prepared_path(
    request: &bcode_tool::ToolPreparationRequest,
    workspace_root: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    let Some(path) = request
        .invocation
        .arguments
        .get("path")
        .and_then(serde_json::Value::as_str)
        .map(PathBuf::from)
    else {
        return Ok(None);
    };
    if path.is_absolute() {
        return Ok(Some(path));
    }
    let root = workspace_root
        .ok_or_else(|| "Filesystem relative path requires workspace host context".to_owned())?;
    Ok(Some(root.join(path)))
}

/// The path that a call declares: the one it names, for the artifact tools its real place.
fn declared_path(
    request: &bcode_tool::ToolPreparationRequest,
    definition: &ToolDefinition,
    workspace_root: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    let path = filesystem_prepared_path(request, workspace_root)?;
    match path {
        Some(named) if definition.name.starts_with("artifact.") => {
            session_artifact_path(&session_artifact_root(request)?, &named).map(Some)
        }
        path => Ok(path),
    }
}

fn filesystem_policy_operation(
    request: &bcode_tool::ToolPreparationRequest,
    definition: &ToolDefinition,
) -> Result<bcode_plugin_sdk::ToolPolicyPreparation, String> {
    let workspace_root = filesystem_workspace_root(request)?;
    if definition.name == "filesystem.multi_edit" {
        if request.invocation.arguments.is_null() {
            return Ok(bcode_plugin_sdk::ToolPolicyPreparation::new(
                true,
                bcode_plugin_sdk::ToolPolicyOperation::Write {
                    paths: Vec::new(),
                    category: "edit".to_owned(),
                },
            )
            .with_identity(path_policy(&["edit"], "edit")));
        }
        let batch =
            batch_request::prepare(&request.invocation.arguments, workspace_root.as_deref())?;
        return Ok(bcode_plugin_sdk::ToolPolicyPreparation::new(
            true,
            bcode_plugin_sdk::ToolPolicyOperation::Write {
                paths: batch
                    .targets
                    .iter()
                    .map(|target| target.path.display().to_string())
                    .collect(),
                category: "edit".to_owned(),
            },
        )
        .with_identity(path_policy(&["edit"], "edit"))
        .with_descriptor(serde_json::to_value(batch).map_err(|error| error.to_string())?));
    }
    let path = declared_path(request, definition, workspace_root.as_deref())?;
    let paths = path
        .as_ref()
        .map(|path| path.display().to_string())
        .into_iter()
        .collect::<Vec<_>>();
    let (requires_permission, identity, operation) = match definition.name.as_str() {
        "filesystem.write" => (
            true,
            path_policy(&["write"], "write"),
            bcode_plugin_sdk::ToolPolicyOperation::Write {
                paths,
                category: "write".to_owned(),
            },
        ),
        "filesystem.edit" => (
            true,
            path_policy(&["edit"], "edit"),
            bcode_plugin_sdk::ToolPolicyOperation::Write {
                paths,
                category: "edit".to_owned(),
            },
        ),
        "filesystem.read" | "filesystem.exists" => (
            false,
            path_policy(&["read"], "read"),
            bcode_plugin_sdk::ToolPolicyOperation::Read { paths },
        ),
        "artifact.metadata" | "artifact.read" | "artifact.grep" => (
            false,
            path_policy(&["read"], "read"),
            bcode_plugin_sdk::ToolPolicyOperation::ReadSessionArtifact { paths },
        ),
        "filesystem.list" => (
            false,
            path_policy(&["ls", "read"], "read"),
            bcode_plugin_sdk::ToolPolicyOperation::Read { paths },
        ),
        "filesystem.find" => (
            false,
            path_policy(&["find", "read"], "read"),
            bcode_plugin_sdk::ToolPolicyOperation::Read { paths },
        ),
        "filesystem.grep" => (
            false,
            path_policy(&["grep", "read"], "read"),
            bcode_plugin_sdk::ToolPolicyOperation::Read { paths },
        ),
        "filesystem.stat" => (
            false,
            path_policy(&["stat", "read"], "read"),
            bcode_plugin_sdk::ToolPolicyOperation::Read { paths },
        ),
        name => return Err(format!("unsupported filesystem policy operation: {name}")),
    };
    Ok(
        bcode_plugin_sdk::ToolPolicyPreparation::new(requires_permission, operation)
            .with_identity(identity)
            .with_descriptor(
                serde_json::to_value(FilesystemPreparationDescriptor {
                    workspace_root,
                    path,
                })
                .map_err(|error| error.to_string())?,
            ),
    )
}

fn apply_filesystem_preparation(
    arguments: &mut serde_json::Value,
    descriptor: &FilesystemPreparationDescriptor,
) -> Result<(), String> {
    let object = arguments
        .as_object_mut()
        .ok_or_else(|| "Filesystem tool arguments must be an object".to_owned())?;
    if !object.contains_key("path") {
        return Ok(());
    }
    let path = descriptor
        .path
        .as_ref()
        .ok_or_else(|| "Filesystem preparation descriptor is missing path".to_owned())?;
    object.insert(
        "path".to_owned(),
        serde_json::Value::String(path.display().to_string()),
    );
    Ok(())
}

fn list_tools() -> ToolList {
    ToolList::with_runtime_stable_discovery(tool_definitions(), |tool| {
        bcode_tool::ToolDiscoveryPolicy::new(!matches!(
            tool.name.as_str(),
            "filesystem.write" | "filesystem.edit" | "filesystem.multi_edit"
        ))
    })
}

fn tool_definitions() -> Vec<ToolDefinition> {
    vec![
        read_tool_definition(),
        write_tool_definition(),
        edit_tool_definition(),
        multi_edit_tool_definition(),
        exists_tool_definition(),
        list_tool_definition(),
        find_tool_definition(),
        grep_tool_definition(),
        stat_tool_definition(),
        artifact_metadata_tool_definition(),
        artifact_read_tool_definition(),
        artifact_grep_tool_definition(),
    ]
}

fn path_policy(aliases: &[&str], category: &str) -> bcode_plugin_sdk::ToolPolicyIdentity {
    bcode_plugin_sdk::ToolPolicyIdentity {
        aliases: aliases.iter().map(ToString::to_string).collect(),
        compatibility_aliases: compatibility_aliases_for(aliases),
        capabilities: aliases
            .iter()
            .map(|alias| format!("filesystem.{alias}"))
            .collect(),
        permission_category: Some(category.to_string()),
    }
}

fn compatibility_aliases_for(aliases: &[&str]) -> Vec<bcode_tool::ToolCompatibilityAlias> {
    aliases
        .iter()
        .filter_map(|alias| match *alias {
            "read" => Some("Read"),
            "write" => Some("Write"),
            "edit" => Some("Edit"),
            "grep" => Some("Grep"),
            "find" => Some("Glob"),
            "ls" => Some("LS"),
            _ => None,
        })
        .map(|name| bcode_tool::ToolCompatibilityAlias::new("claude", name))
        .collect()
}

fn read_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: "filesystem.read".to_string(),
        description: "Read a file. Supports UTF-8 text files and images (PNG, JPEG, GIF, WebP). Image files are returned as model-visible image attachments with metadata. If the user asks what text an image or screenshot says, use ocr.extract instead of this tool.".to_string(),
        input_schema: json!({
            "type": "object",
            "required": ["path"],
            "properties": {
                "path": { "type": "string" },
                "offset": { "type": "integer", "minimum": 1, "description": "1-indexed line number to start reading from for text files" },
                "line_offset_bytes": { "type": "integer", "minimum": 0, "description": "Bytes to skip in the line at offset. Use it to continue inside a line that was too long for one result" },
                "limit": { "type": "integer", "minimum": 1, "description": "Maximum number of text lines to return" }
            }
        }),
    }
}

fn write_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: "filesystem.write".to_string(),
        description: "Write a UTF-8 text file, creating parent directories. Emit the path argument before contents so live previews can identify the file type.".to_string(),
        input_schema: json!({
            "type": "object",
            "required": ["path", "contents"],
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Target file path. Provide this before contents."
                },
                "contents": {
                    "type": "string",
                    "description": "Complete UTF-8 file contents. Provide after path."
                }
            }
        }),
    }
}

fn multi_edit_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: "filesystem.multi_edit".to_owned(),
        description: "Replace unique exact matches across existing UTF-8 files. All edits match original snapshots, not earlier replacements. Overlaps and duplicate targets are rejected. Validates the whole batch before writing; publication is per-file, not transactional. Inspect partial or unknown outcomes before retrying.".to_owned(),
        input_schema: json!({
            "type": "object", "additionalProperties": false, "required": ["files"],
            "properties": {"files": {
                "type": "array", "minItems": 1, "maxItems": 64,
                "items": {"type": "object", "additionalProperties": false, "required": ["path", "edits"],
                    "properties": {
                        "path": {"type": "string", "minLength": 1},
                        "edits": {"type": "array", "minItems": 1, "maxItems": 1024,
                            "items": {"type": "object", "additionalProperties": false,
                                "required": ["old_text", "new_text"],
                                "properties": {
                                    "old_text": {"type": "string", "minLength": 1},
                                    "new_text": {"type": "string"}
                                }
                            }
                        }
                    }
                }
            }}
        }),
    }
}

fn edit_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: "filesystem.edit".to_string(),
        description: "Replace one unique text occurrence in a UTF-8 text file. Emit the path argument before old_text and new_text so live previews can identify the file type.".to_string(),
        input_schema: json!({
            "type": "object",
            "required": ["path", "old_text", "new_text"],
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Target file path. Provide this before old_text and new_text."
                },
                "old_text": {
                    "type": "string",
                    "description": "Exact existing text to replace. Provide after path."
                },
                "new_text": {
                    "type": "string",
                    "description": "Replacement text. Provide after path."
                }
            }
        }),
    }
}

fn exists_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: "filesystem.exists".to_string(),
        description: "Check whether a path exists".to_string(),
        input_schema: json!({
            "type": "object",
            "required": ["path"],
            "properties": { "path": { "type": "string" } }
        }),
    }
}

fn list_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: "filesystem.list".to_string(),
        description: "List directory entries. An entry that cannot be resolved, such as a dangling symlink, has kind `broken` and an `error`. A recursive listing does not enter symlinked directories. `skipped.denied` counts entries that the permission rules do not let this call read; they are left out.".to_string(),
        input_schema: json!({
            "type": "object",
            "required": ["path"],
            "properties": {
                "path": { "type": "string" },
                "recursive": { "type": "boolean" },
                "max_entries": { "type": "integer", "minimum": 1 },
                "timeout_ms": { "type": "integer", "minimum": 1 }
            }
        }),
    }
}

fn find_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: "filesystem.find".to_string(),
        description: "Find paths by glob pattern. A pattern without a slash matches entry names at any depth (`*.rs`, `.gitignore`); a pattern with a slash matches the whole path relative to `path` (`src/*.rs`, `**/src/*.rs`). `*` stays within one path component and `**` spans them; a trailing slash matches directories only. Matching is case-sensitive. Hidden entries are included. Git-ignored entries, entries that an `.ignore` file names, and the contents of `.git` are left out unless `include_ignored` is set. Symlinked directories are not entered. `partial` and `message` tell what was left out; `skipped.denied` counts matches that the permission rules do not let this call read.".to_string(),
        input_schema: json!({
            "type": "object",
            "required": ["path", "pattern"],
            "properties": {
                "path": { "type": "string" },
                "pattern": { "type": "string" },
                "include_ignored": { "type": "boolean", "description": "Also search ignored entries, such as build output, and the contents of .git" },
                "max_results": { "type": "integer", "minimum": 1 },
                "timeout_ms": { "type": "integer", "minimum": 1 }
            }
        }),
    }
}

fn grep_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: "filesystem.grep".to_string(),
        description: "Search text in a file or below a directory. Provide either `pattern` or `patterns` (a line matches if any pattern matches, logical OR as in `rg -e`; each matching line is reported and counted once). Patterns are literal unless `regex` is set. Mode `files` lists the files with a match, `count` their numbers of matching lines, and `matches` (the default) shows the lines, with `context` those around them. Use `max_matches_per_file` in `matches` mode to cap hits per file (`more_in_file` reports omitted hits). Hidden and Git-ignored files are left out unless a glob (`glob`/`include`) or option includes them. If `partial` is true there may be more: with `next`, pass it as `cursor` and leave the other arguments unchanged; without it, `message` says why. `skipped` counts what was not searched. A match with `excerpt` is a part of a long line; filesystem.read shows the rest (`offset`: line_number, `line_offset_bytes`).".to_string(),
        input_schema: json!({
            "type": "object",
            "required": ["path"],
            "properties": {
                "path": { "type": "string", "description": "File or directory" },
                "pattern": { "type": "string", "description": "Single pattern matching within one line. Provide either `pattern` or `patterns`" },
                "patterns": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "Multiple patterns matching within one line; a line matches if any pattern matches (logical OR, as in rg -e). Provide either `pattern` or `patterns`" },
                "regex": { "type": "boolean", "description": "Patterns are regular expressions in Rust syntax, as in rg: `a|b`, `\\bfn\\s+\\w+`; no look-around or backreferences" },
                "ignore_case": { "type": "boolean" },
                "smart_case": { "type": "boolean", "description": "Ignore case unless a pattern has an uppercase letter" },
                "whole_word": { "type": "boolean" },
                "mode": { "type": "string", "enum": ["matches", "files", "count"] },
                "context": { "type": "integer", "minimum": 0, "maximum": 50, "description": "Lines to show before and after each match" },
                "before_context": { "type": "integer", "minimum": 0, "maximum": 50 },
                "after_context": { "type": "integer", "minimum": 0, "maximum": 50 },
                "glob": { "type": "string", "description": "Only files that match, by .gitignore rules relative to path: `*.rs`, `*.{ts,tsx}`, `src/**/*.md`" },
                "include": { "type": "array", "items": { "type": "string" }, "description": "Only files that match any of these include globs, by .gitignore rules relative to path: `[\"src/**/*.rs\", \"Cargo.toml\"]`" },
                "exclude": { "type": "array", "items": { "type": "string" }, "description": "Globs of files and directories to leave out" },
                "types": { "type": "array", "items": { "type": "string" }, "description": "Only files of these types, by the names of rg: rust, py, ts, …" },
                "include_hidden": { "type": "boolean" },
                "include_ignored": { "type": "boolean" },
                "max_matches": { "type": "integer", "minimum": 1, "description": "Most lines (default 100), or files in the other modes (default 1000)" },
                "max_matches_per_file": { "type": "integer", "minimum": 1, "description": "Most matching lines returned per file in `matches` mode. Omitted matches are reported on the file's last match as `more_in_file` and mark the response `partial`" },
                "max_bytes": { "type": "integer", "minimum": 1, "description": "Most bytes of results (default 12000, which fits one tool result)" },
                "max_line_bytes": { "type": "integer", "minimum": 16, "description": "Longer lines are cut around the match (default 1000)" },
                "cursor": { "type": "string", "description": "The `next` of the previous result" },
                "timeout_ms": { "type": "integer", "minimum": 1 }
            }
        }),
    }
}

fn stat_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: "filesystem.stat".to_string(),
        description: "Read filesystem metadata for a path".to_string(),
        input_schema: json!({
            "type": "object",
            "required": ["path"],
            "properties": { "path": { "type": "string" } }
        }),
    }
}

fn artifact_metadata_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: "artifact.metadata".to_string(),
        description: "Read metadata for a saved tool-output artifact of this session".to_string(),
        input_schema: json!({
            "type": "object",
            "required": ["path"],
            "properties": { "path": { "type": "string" } }
        }),
    }
}

fn artifact_read_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: "artifact.read".to_string(),
        description: "Read a bounded text slice from a saved tool-output artifact. Supports byte offsets and tail reads without loading the whole artifact into model context. Bytes that are not UTF-8 appear as U+FFFD; `offset_bytes` and `returned_bytes` count the bytes of the file, so the next read starts at their sum.".to_string(),
        input_schema: json!({
            "type": "object",
            "required": ["path"],
            "properties": {
                "path": { "type": "string" },
                "offset_bytes": { "type": "integer", "minimum": 0, "description": "0-indexed byte offset to start reading from" },
                "max_bytes": { "type": "integer", "minimum": 1, "description": "Maximum bytes to return" },
                "from_end": { "type": "boolean", "description": "Read the last max_bytes bytes of the artifact" }
            }
        }),
    }
}

fn artifact_grep_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: "artifact.grep".to_string(),
        description: "Search a saved tool-output artifact of this session. Provide either `pattern` or `patterns` (logical OR; each matching line is reported once). Patterns are literal unless `regex` is set. Results are bounded by `max_matches`, `max_bytes`, and `max_line_bytes`; if `partial` is true and `next` is set, pass `next` as `cursor` to continue.".to_string(),
        input_schema: json!({
            "type": "object",
            "required": ["path"],
            "properties": {
                "path": { "type": "string" },
                "pattern": { "type": "string", "description": "Single pattern matching within one line. Provide either `pattern` or `patterns`" },
                "patterns": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "Multiple patterns matching within one line (logical OR). Provide either `pattern` or `patterns`" },
                "regex": { "type": "boolean", "description": "Patterns are regular expressions in Rust syntax, as in rg" },
                "ignore_case": { "type": "boolean" },
                "smart_case": { "type": "boolean", "description": "Ignore case unless a pattern has an uppercase letter" },
                "whole_word": { "type": "boolean" },
                "context": { "type": "integer", "minimum": 0, "maximum": 50, "description": "Lines to show before and after each match" },
                "before_context": { "type": "integer", "minimum": 0, "maximum": 50 },
                "after_context": { "type": "integer", "minimum": 0, "maximum": 50 },
                "max_matches": { "type": "integer", "minimum": 1 },
                "max_bytes": { "type": "integer", "minimum": 1, "description": "Most bytes of results (default 12000)" },
                "max_line_bytes": { "type": "integer", "minimum": 16, "description": "Longer lines are cut around the match (default 1000)" },
                "cursor": { "type": "string", "description": "The `next` of the previous result" },
                "timeout_ms": { "type": "integer", "minimum": 1 }
            }
        }),
    }
}

fn filesystem_request_payload(operation: &str, arguments: &serde_json::Value) -> serde_json::Value {
    arguments.as_object().map_or_else(
        || json!({"operation": operation, "arguments": arguments}),
        |arguments| {
            let mut payload = arguments.clone();
            payload.insert(
                "operation".to_owned(),
                serde_json::Value::String(operation.to_owned()),
            );
            serde_json::Value::Object(payload)
        },
    )
}

async fn publish_filesystem_result_presentation(
    presentation: &mut PrimaryPresentationPublisher,
    response: &ToolInvocationResponse,
) {
    if let Some(ToolInvocationResult::Artifact { artifact }) = &response.result {
        let _ = presentation
            .replace_as(
                artifact.schema.clone(),
                artifact.schema_version,
                &artifact.metadata,
            )
            .await;
    } else {
        let payload = json!({
            "output": response.output,
            "is_error": response.is_error,
        });
        let _ = presentation
            .replace_as("bcode.filesystem.result", 1, &payload)
            .await;
    }
}

async fn invoke_tool(
    context: &ProductInvocationContext,
    events: &ToolEventSink,
    request: &ToolInvocationRequest,
) -> ToolInvocationResponse {
    if context.cancellation.is_cancelled() {
        return ToolInvocationResponse {
            output: "filesystem tool cancelled".to_string(),
            is_error: true,
            content: Vec::new(),
            full_output: None,
            result: None,
        };
    }
    let _mutation_guard = if matches!(
        request.name.as_str(),
        "filesystem.write" | "filesystem.edit" | "filesystem.multi_edit"
    ) {
        match coordination::acquire(&|| context.cancellation.is_cancelled()) {
            Ok(guard) => Some(guard),
            Err(error) => return tool_io_error(&error),
        }
    } else {
        None
    };
    if request.name == "filesystem.multi_edit" {
        return invoke_batch(context, events, request).await;
    }
    let descriptor = match serde_json::from_value::<FilesystemPreparationDescriptor>(
        request.preparation_descriptor.clone(),
    ) {
        Ok(descriptor) => descriptor,
        Err(error) => {
            return tool_error(format!(
                "invalid Filesystem preparation descriptor: {error}"
            ));
        }
    };
    let request_payload = filesystem_request_payload(&request.name, &request.arguments);
    let mut presentation = context.primary_presentation(
        events,
        FILESYSTEM_PLUGIN_ID,
        &request.tool_call_id,
        FILESYSTEM_REQUEST_SCHEMA,
        1,
    );
    let _ = presentation.replace(&request_payload).await;
    let mut arguments = request.arguments.clone();
    if let Err(error) = apply_filesystem_preparation(&mut arguments, &descriptor) {
        return tool_error(error);
    }
    let cwd = descriptor.workspace_root.as_deref();
    let response = match request.name.as_str() {
        "filesystem.read" => tool_read(arguments, cwd, &request.tool_call_id, &context.host).await,
        "filesystem.write" => tool_write(arguments, None, &request.tool_call_id),
        "filesystem.edit" => match batch_request::snapshot_limits(&context.config.config) {
            Ok(limits) => tool_edit(
                arguments,
                None,
                &request.tool_call_id,
                limits.max_file_bytes,
                &|| context.cancellation.is_cancelled(),
            ),
            Err(error) => tool_error(error),
        },
        "filesystem.exists" => tool_exists(arguments, None, &request.tool_call_id),
        "filesystem.list" => {
            tool_list(arguments, None, context, events, &request.tool_call_id).await
        }
        "filesystem.find" => {
            tool_find(arguments, None, context, events, &request.tool_call_id).await
        }
        "filesystem.grep" => {
            tool_grep(arguments, None, context, events, &request.tool_call_id).await
        }
        "filesystem.stat" => tool_stat(arguments, None, &request.tool_call_id),
        "artifact.metadata" => tool_artifact_metadata(arguments, None, &request.tool_call_id),
        "artifact.read" => tool_artifact_read(arguments, None, &request.tool_call_id),
        "artifact.grep" => {
            tool_artifact_grep(
                arguments,
                None,
                &context.cancellation,
                &request.tool_call_id,
            )
            .await
        }
        _ => ToolInvocationResponse {
            output: format!("unknown filesystem tool: {}", request.name),
            is_error: true,
            content: Vec::new(),
            full_output: None,
            result: None,
        },
    };
    publish_filesystem_result_presentation(&mut presentation, &response).await;
    response
}

async fn invoke_batch(
    context: &ProductInvocationContext,
    events: &ToolEventSink,
    request: &ToolInvocationRequest,
) -> ToolInvocationResponse {
    let mut presentation = context.primary_presentation(
        events,
        FILESYSTEM_PLUGIN_ID,
        &request.tool_call_id,
        FILESYSTEM_REQUEST_SCHEMA,
        1,
    );
    let _ = presentation
        .replace(&filesystem_request_payload(
            &request.name,
            &request.arguments,
        ))
        .await;
    let checked = serde_json::from_value::<batch_request::PreparedBatch>(
        request.preparation_descriptor.clone(),
    )
    .map_err(|error| format!("invalid multi-edit preparation: {error}"))
    .and_then(|descriptor| {
        let limits = batch_request::snapshot_limits(&context.config.config)?;
        Ok((descriptor, limits))
    });
    let checked = match checked {
        Ok((descriptor, limits)) => {
            batch_request::execute_with_changes(
                &request.arguments,
                &descriptor,
                limits,
                &|| context.cancellation.is_cancelled(),
                &RetainedChanges {
                    host: &context.host,
                    invocation_id: &request.tool_call_id,
                },
            )
            .await
        }
        Err(error) => Err(error),
    };
    let response = batch_tool_response(checked, &request.tool_call_id);
    publish_filesystem_result_presentation(&mut presentation, &response).await;
    response
}

/// Keeps the texts of changes too large for the outcome as artifacts of the invocation.
struct RetainedChanges<'a> {
    host: &'a InvocationHostPort,
    invocation_id: &'a str,
}

impl batch_request::RetainChange for RetainedChanges<'_> {
    async fn retain(&self, index: usize, old: &str, new: &str) -> serde_json::Value {
        // Each source is already bounded by the batch snapshot limits. Store raw UTF-8
        // separately to avoid JSON escaping amplification and allow bounded text reads.
        let mut references = serde_json::Map::new();
        let diff = batch_request::retained_diff(old, new);
        for (side, text) in [("old", old), ("new", new), ("diff", diff.as_str())] {
            let source = ChangeSource {
                host: self.host,
                artifact_id: format!("{}-batch-{index}-{side}", self.invocation_id),
                metadata: json!({"schema":"bcode.filesystem.change-source", "version":1, "file_index":index, "side":side}),
            };
            let value = retain_source_parts(text.as_bytes(), &source).await;
            references.insert(side.to_owned(), value);
        }
        serde_json::Value::Object(references)
    }
}

/// Stores the parts of one source, and answers what became of each.
trait SourceParts: Sync {
    fn write(&self, part: usize, bytes: &[u8]) -> impl Future<Output = serde_json::Value> + Send;
}

/// One side of a change, stored with the host.
struct ChangeSource<'a> {
    host: &'a InvocationHostPort,
    artifact_id: String,
    metadata: serde_json::Value,
}

impl SourceParts for ChangeSource<'_> {
    async fn write(&self, part: usize, bytes: &[u8]) -> serde_json::Value {
        let written = self
            .host
            .write_artifact(Artifact {
                artifact_id: format!("{}-{part}", self.artifact_id),
                content_type: "application/octet-stream".to_owned(),
                content: bytes.to_vec(),
                metadata: self.metadata.clone(),
                part: None,
            })
            .await;
        written.map_or_else(
            |_| json!({"unavailable":true,"reason":"bridge_unavailable"}),
            retained_source_value,
        )
    }
}

async fn retain_source_parts(bytes: &[u8], source: &impl SourceParts) -> serde_json::Value {
    let initial = source.write(0, bytes).await;
    if initial["reason"] != "size_limit" {
        return initial;
    }
    let Some(limit) = initial["max_bytes"]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
    else {
        return initial;
    };
    if limit == 0 || bytes.len().div_ceil(limit) > 64 {
        return initial;
    }
    let mut parts = Vec::new();
    for (index, chunk) in bytes.chunks(limit).enumerate() {
        let mut part = source.write(index + 1, chunk).await;
        if part["unavailable"] == true {
            return part;
        }
        part["offset"] = json!(index * limit);
        parts.push(part);
    }
    json!({"version":1,"byte_len":bytes.len(),"parts":parts})
}

fn retained_source_value(outcome: ArtifactOutcome) -> serde_json::Value {
    match outcome {
        ArtifactOutcome::Written {
            artifact_id,
            byte_len,
            reference,
        } => {
            json!({"artifact_id":artifact_id,"byte_len":byte_len,"reference":reference})
        }
        ArtifactOutcome::TooLarge { max_bytes } => {
            json!({"unavailable":true,"reason":"size_limit","max_bytes":max_bytes})
        }
        ArtifactOutcome::Cancelled => json!({"unavailable":true,"reason":"cancelled"}),
        // Do not propagate arbitrary host diagnostics into public result metadata.
        ArtifactOutcome::Failed { .. } | ArtifactOutcome::Held => {
            json!({"unavailable":true,"reason":"storage_failure"})
        }
    }
}

fn batch_tool_response(
    checked: Result<serde_json::Value, String>,
    tool_call_id: &str,
) -> ToolInvocationResponse {
    match checked {
        Ok(outcome) => ToolInvocationResponse {
            output: compact_batch_output(&outcome),
            is_error: outcome["is_error"].as_bool().unwrap_or(true),
            content: Vec::new(),
            full_output: None,
            result: Some(batch_outcome_artifact(tool_call_id, outcome)),
        },
        Err(error) => tool_error(error),
    }
}

/// Keep model-facing outcomes independent of potentially large presentation text.
fn compact_batch_output(outcome: &serde_json::Value) -> String {
    let files =
        outcome["files"].as_array().map(|files| {
            files.iter().map(|file| {
            let change = &file["change"];
            json!({
                "path": file["path"],
                "status": file["status"],
                "error": file["error"],
                "change": if change.is_null() { serde_json::Value::Null } else {
                    json!({"available": change["omitted"] == false, "reason": change["reason"], "retained": change["retained"]})
                }
            })
        }).collect::<Vec<_>>()
        });
    json!({"version": outcome["version"], "is_error": outcome["is_error"], "files": files})
        .to_string()
}

/// Version one records ordered per-file publication outcomes, including unknown
/// outcomes. Consumers must reject unsupported schema versions rather than infer
/// success from unfamiliar statuses. The text response remains the generic fallback.
fn batch_outcome_artifact(tool_call_id: &str, outcome: serde_json::Value) -> ToolInvocationResult {
    let refs = outcome["files"].as_array().into_iter().flatten().enumerate().flat_map(|(index, file)| {
        ["old", "new", "diff"].into_iter().flat_map(move |side| {
            let retained = &file["change"]["retained"][side];
            let parts = retained["parts"].as_array().map_or_else(|| vec![retained], |parts| parts.iter().collect());
            parts.into_iter().enumerate().filter_map(move |(part_index, part)| {
                let uri = part["reference"]["uri"].as_str()?;
                Some(bcode_tool::ToolArtifactRef {
                    key: if retained["parts"].is_array() { format!("file-{index}-{side}-{part_index}") } else { format!("file-{index}-{side}") },
                    content_type: Some("application/octet-stream".to_owned()),
                    storage_uri: Some(uri.to_owned()),
                    byte_len: part["byte_len"].as_u64(),
                    metadata: Some(json!({"file_index":index,"side":side,"path":file["path"],"artifact_id":part["artifact_id"],"offset":part["offset"]})),
                })
            })
        })
    }).collect();
    ToolInvocationResult::Artifact {
        artifact: ToolArtifact {
            artifact_id: format!("{tool_call_id}-filesystem-batch"),
            producer_plugin_id: "bcode.filesystem".to_owned(),
            schema: "bcode.filesystem.batch".to_owned(),
            schema_version: 1,
            tool_call_id: Some(tool_call_id.to_owned()),
            title: Some("Batch file changes".to_owned()),
            metadata: outcome,
            refs,
        },
    }
}

async fn tool_read(
    arguments: serde_json::Value,
    cwd: Option<&Path>,
    tool_call_id: &str,
    host: &InvocationHostPort,
) -> ToolInvocationResponse {
    match serde_json::from_value::<ReadRequest>(arguments) {
        Ok(request) => {
            read_path_for_tool(
                &resolve_session_path(cwd, &request.path),
                &request,
                cwd.unwrap_or_else(|| Path::new(".")),
                tool_call_id,
                host,
            )
            .await
        }
        Err(error) => tool_json_error(&error),
    }
}

async fn read_path_for_tool(
    path: &Path,
    request: &ReadRequest,
    working_directory: &Path,
    tool_call_id: &str,
    host: &InvocationHostPort,
) -> ToolInvocationResponse {
    match image_file_metadata(path) {
        Ok(Some(image)) => {
            image_tool_response(path, image, working_directory, tool_call_id, host).await
        }
        Ok(None) => match std::fs::read(path) {
            Ok(bytes) => text_tool_response(path, request, &bytes, working_directory, tool_call_id),
            Err(error) => tool_io_error(&error),
        },
        Err(error) => tool_io_error(&error),
    }
}

use sha2::Digest;

fn text_tool_response(
    path: &Path,
    request: &ReadRequest,
    bytes: &[u8],
    working_directory: &Path,
    tool_call_id: &str,
) -> ToolInvocationResponse {
    let Ok(contents) = std::str::from_utf8(bytes) else {
        return ToolInvocationResponse {
            output: format!(
                "Binary file could not be decoded as UTF-8.\nPath: {}\nSize: {} bytes\nUse a specialized tool to inspect this file type.",
                display(path, working_directory),
                bytes.len()
            ),
            is_error: true,
            content: Vec::new(),
            full_output: None,
            result: None,
        };
    };
    let lines = contents.lines().collect::<Vec<_>>();
    let total_lines = lines.len();
    let start_line = request
        .offset
        .unwrap_or(1)
        .saturating_sub(1)
        .min(total_lines);
    let max_lines = request.limit.unwrap_or(DEFAULT_READ_MAX_LINES).max(1);
    let first_line_offset = lines.get(start_line).map_or(0, |line| {
        line.ceil_char_boundary(request.line_offset_bytes.unwrap_or(0).min(line.len()))
    });
    let mut next_line_offset = None;
    let mut selected = Vec::new();
    let mut retained_bytes = 0usize;
    for line in lines.iter().skip(start_line).take(max_lines) {
        if selected.is_empty() {
            let rest = &line[first_line_offset..];
            let shown = rest.floor_char_boundary(DEFAULT_READ_MAX_BYTES);
            selected.push(&rest[..shown]);
            if shown < rest.len() {
                retained_bytes = shown;
                next_line_offset = Some(first_line_offset.saturating_add(shown));
                break;
            }
            retained_bytes = shown.saturating_add(1);
            continue;
        }
        let line_bytes = line.len().saturating_add(1);
        if retained_bytes.saturating_add(line_bytes) > DEFAULT_READ_MAX_BYTES {
            break;
        }
        selected.push(*line);
        retained_bytes = retained_bytes.saturating_add(line_bytes);
    }
    let content_sha256 = hex::encode(sha2::Sha256::digest(bytes));
    let mut output = selected.join("\n");
    let next_line = start_line.saturating_add(selected.len()).saturating_add(1);
    let truncated = next_line <= total_lines || next_line_offset.is_some();
    if let Some(next_line_offset) = next_line_offset {
        let line_number = start_line.saturating_add(1);
        let _ = write!(
            output,
            "\n\n[Showing bytes {first_line_offset}-{next_line_offset} of the {} bytes in line {line_number} of {total_lines}. Use offset={line_number} and line_offset_bytes={next_line_offset} to continue.]",
            lines[start_line].len()
        );
    } else if truncated {
        let _ = write!(
            output,
            "\n\n[Showing lines {}-{} of {total_lines}. Use offset={next_line} to continue.]",
            start_line.saturating_add(1),
            start_line.saturating_add(selected.len())
        );
    }
    let _ = write!(
        output,
        "\n\n[Source bytes: {}; SHA-256: {content_sha256}. Digest covers the entire file, not only displayed lines.]",
        bytes.len()
    );
    ToolInvocationResponse {
        output: output.clone(),
        is_error: false,
        content: Vec::new(),
        full_output: None,
        result: Some(filesystem_artifact_result(
            tool_call_id,
            "read",
            "bcode.filesystem.read",
            "File contents",
            json!({
                "path": path.display().to_string(),
                "start_line": start_line.saturating_add(1),
                "end_line": start_line.saturating_add(selected.len()),
                "total_lines": total_lines,
                (TOOL_ARTIFACT_OUTPUT_LINES_KEY): selected.len(),
                "line_offset_bytes": first_line_offset,
                "next_line_offset_bytes": next_line_offset,
                "returned_bytes": retained_bytes,
                "total_bytes": bytes.len(),
                "content_sha256": content_sha256,
                "truncated": truncated,
                "contents": output,
            }),
        )),
    }
}

fn tool_artifact_metadata(
    arguments: serde_json::Value,
    cwd: Option<&Path>,
    tool_call_id: &str,
) -> ToolInvocationResponse {
    match serde_json::from_value::<ArtifactMetadataRequest>(arguments) {
        Ok(request) => {
            let path = resolve_session_path(cwd, &request.path);
            json_tool_response_with_artifact(
                serde_json::to_value(artifact_metadata_response(&path)),
                tool_call_id,
                "artifact-metadata",
                "bcode.filesystem.artifact.metadata",
                "Artifact metadata",
            )
        }
        Err(error) => tool_json_error(&error),
    }
}

fn artifact_metadata_response(path: &Path) -> ArtifactMetadataResponse {
    match std::fs::metadata(path) {
        Ok(metadata) => ArtifactMetadataResponse {
            path: path.display().to_string(),
            exists: true,
            kind: metadata_kind(&metadata),
            byte_len: Some(metadata.len()),
            content_type: artifact_content_type(path),
            complete: Some(true),
            message: Some(
                "Artifact byte length reflects retained bytes on disk; upstream tool capture may have been bounded."
                    .to_string(),
            ),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => ArtifactMetadataResponse {
            path: path.display().to_string(),
            exists: false,
            kind: "missing".to_string(),
            byte_len: None,
            content_type: None,
            complete: None,
            message: Some(error.to_string()),
        },
        Err(error) => ArtifactMetadataResponse {
            path: path.display().to_string(),
            exists: false,
            kind: "error".to_string(),
            byte_len: None,
            content_type: None,
            complete: None,
            message: Some(error.to_string()),
        },
    }
}

fn tool_artifact_read(
    arguments: serde_json::Value,
    cwd: Option<&Path>,
    tool_call_id: &str,
) -> ToolInvocationResponse {
    match serde_json::from_value::<ArtifactReadRequest>(arguments) {
        Ok(request) => match read_artifact(&resolve_session_path(cwd, &request.path), &request) {
            Ok(response) => json_tool_response_with_artifact(
                serde_json::to_value(response),
                tool_call_id,
                "artifact-read",
                "bcode.filesystem.artifact.read",
                "Artifact bytes",
            ),
            Err(error) => ToolInvocationResponse {
                output: error,
                is_error: true,
                content: Vec::new(),
                full_output: None,
                result: None,
            },
        },
        Err(error) => tool_json_error(&error),
    }
}

fn read_artifact(
    path: &Path,
    request: &ArtifactReadRequest,
) -> Result<ArtifactReadResponse, String> {
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    let total_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let max_bytes = request.max_bytes.unwrap_or(DEFAULT_ARTIFACT_READ_MAX_BYTES);
    let requested_offset = if request.from_end {
        bytes.len().saturating_sub(max_bytes)
    } else {
        usize::try_from(request.offset_bytes.unwrap_or(0)).unwrap_or(usize::MAX)
    };
    let (start, end) = artifact_slice(&bytes, requested_offset, max_bytes, request.from_end);
    let contents = String::from_utf8_lossy(&bytes[start..end]).into_owned();
    Ok(ArtifactReadResponse {
        path: path.display().to_string(),
        offset_bytes: u64::try_from(start).unwrap_or(u64::MAX),
        returned_bytes: end.saturating_sub(start),
        total_bytes,
        from_end: request.from_end,
        truncated: start > 0 || end < bytes.len(),
        contents,
    })
}

async fn tool_artifact_grep(
    arguments: serde_json::Value,
    cwd: Option<&Path>,
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
    tool_call_id: &str,
) -> ToolInvocationResponse {
    match serde_json::from_value::<ArtifactGrepRequest>(arguments) {
        Ok(request) => {
            match grep_artifact(
                &resolve_session_path(cwd, &request.path),
                &request,
                cancellation,
            )
            .await
            {
                Ok(response) => {
                    let result = (|| {
                        Ok((
                            serde_json::to_string(&response)?,
                            serde_json::to_value(&response)?,
                        ))
                    })();
                    json_tool_response(
                        result,
                        tool_call_id,
                        "artifact-grep",
                        "bcode.filesystem.artifact.grep",
                        "Artifact matches",
                    )
                }
                Err(error) => ToolInvocationResponse {
                    output: error,
                    is_error: true,
                    content: Vec::new(),
                    full_output: None,
                    result: None,
                },
            }
        }
        Err(error) => tool_json_error(&error),
    }
}

struct NoDirectoryReads;

impl text_search::Readable for NoDirectoryReads {
    fn readable(
        &self,
        _paths: &[PathBuf],
    ) -> impl Future<Output = Result<Vec<bool>, std::io::Error>> + Send {
        std::future::ready(Err(std::io::Error::other(
            "artifact.grep only searches a single file",
        )))
    }
}

async fn grep_artifact(
    path: &Path,
    request: &ArtifactGrepRequest,
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
) -> Result<ArtifactGrepResponse, String> {
    let metadata = std::fs::metadata(path).map_err(|error| error.to_string())?;
    if !metadata.is_file() {
        return Err(format!("{}: artifact path is not a file", path.display()));
    }
    let grep_request = GrepRequest {
        path: path.to_path_buf(),
        pattern: request.pattern.clone(),
        patterns: request.patterns.clone(),
        regex: request.regex,
        ignore_case: request.ignore_case,
        smart_case: request.smart_case,
        whole_word: request.whole_word,
        mode: text_search::Mode::Matches,
        context: request.context,
        before_context: request.before_context,
        after_context: request.after_context,
        max_matches: Some(
            request
                .max_matches
                .unwrap_or(DEFAULT_ARTIFACT_GREP_MAX_MATCHES),
        ),
        max_bytes: request.max_bytes,
        max_line_bytes: request.max_line_bytes,
        cursor: request.cursor.clone(),
        timeout_ms: request.timeout_ms,
        ..GrepRequest::default()
    };
    let response =
        text_search::search_artifact_text(&grep_request, &NoDirectoryReads, cancellation)
            .await
            .map_err(|error| error.to_string())?;
    Ok(ArtifactGrepResponse {
        path: path.display().to_string(),
        matches: response.matches.unwrap_or_default(),
        total_bytes: metadata.len(),
        partial: response.partial || !response.skipped.is_empty(),
        next: response.next,
        message: response.message,
    })
}

fn artifact_content_type(path: &Path) -> Option<String> {
    match path.extension().and_then(std::ffi::OsStr::to_str) {
        Some("json") => Some("application/json".to_string()),
        Some("txt") => Some("text/plain".to_string()),
        _ => None,
    }
}

/// The byte range to return for a requested offset and size.
///
/// The range never splits a valid character. It holds at least one character whenever bytes
/// remain and `max_bytes` is not zero, even if that character is larger than `max_bytes`, so
/// that repeated reads always advance.
fn artifact_slice(bytes: &[u8], offset: usize, max_bytes: usize, from_end: bool) -> (usize, usize) {
    let offset = offset.min(bytes.len());
    let limit = offset.saturating_add(max_bytes).min(bytes.len());
    let start = split_character(bytes, offset).map_or(offset, |character| character.end);
    let end = split_character(bytes, limit)
        .map_or(limit, |character| character.start)
        .max(start);
    if start < end || max_bytes == 0 {
        return (start, end);
    }
    if start < bytes.len() {
        let next = start + 1;
        let end = split_character(bytes, next).map_or(next, |character| character.end);
        return (start, end);
    }
    if from_end {
        let start = split_character(bytes, offset).map_or(offset, |character| character.start);
        return (start, end);
    }
    (start, end)
}

/// The valid UTF-8 character that a cut at `index` would split, if any. Only the bytes around
/// `index` count, so invalid bytes elsewhere do not matter.
fn split_character(bytes: &[u8], index: usize) -> Option<std::ops::Range<usize>> {
    (index.saturating_sub(3)..index).find_map(|start| {
        let length = match bytes[start] {
            0xC2..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF4 => 4,
            _ => return None,
        };
        let end = start + length;
        let character = bytes.get(start..end)?;
        (end > index && std::str::from_utf8(character).is_ok()).then_some(start..end)
    })
}

/// Store the image's bytes with the session, so a request can carry the picture itself.
async fn store_image(
    path: &Path,
    image: &ImageFileMetadata,
    tool_call_id: &str,
    host: &InvocationHostPort,
) -> Result<bcode_tool::ToolArtifactRef, String> {
    if !host.is_available() {
        return Err("this host does not store images".to_owned());
    }
    let written = host
        .write_artifact(Artifact {
            artifact_id: format!("{tool_call_id}-filesystem-image-bytes"),
            content_type: image.mime_type.clone(),
            content: std::fs::read(path).map_err(|error| error.to_string())?,
            metadata: json!({
                "width": image.width,
                "height": image.height,
                "source_path": path.display().to_string(),
            }),
            part: None,
        })
        .await
        .map_err(|error| error.to_string())?;
    match written {
        ArtifactOutcome::Written {
            artifact_id,
            byte_len,
            reference,
        } => Ok(bcode_tool::ToolArtifactRef {
            key: "inline-image".to_owned(),
            content_type: Some(image.mime_type.clone()),
            storage_uri: reference
                .get("uri")
                .and_then(serde_json::Value::as_str)
                .map(ToOwned::to_owned),
            byte_len: Some(byte_len),
            metadata: Some(json!({
                "artifact_id": artifact_id,
                "width": image.width,
                "height": image.height,
            })),
        }),
        ArtifactOutcome::TooLarge { max_bytes } => Err(format!(
            "it is larger than {max_bytes} bytes; read a smaller copy"
        )),
        ArtifactOutcome::Cancelled => Err("the read was cancelled".to_owned()),
        ArtifactOutcome::Failed { message, .. } => Err(message),
        ArtifactOutcome::Held => Err("the host stored only a part of it".to_owned()),
    }
}

async fn image_tool_response(
    path: &Path,
    image: ImageFileMetadata,
    working_directory: &Path,
    tool_call_id: &str,
    host: &InvocationHostPort,
) -> ToolInvocationResponse {
    let metadata = std::fs::metadata(path);
    let byte_len = metadata.as_ref().map_or(0, std::fs::Metadata::len);
    let mime_type = image.mime_type.clone();
    let stored = store_image(path, &image, tool_call_id, host).await;
    let outcome = match &stored {
        Ok(_) => {
            "The image is attached for visual inspection when the model accepts images.".to_owned()
        }
        Err(reason) => format!("The image could not be attached, so it is not visible: {reason}."),
    };
    let output = format!(
        "Read image file [{}]\nPath: {}\nDimensions: {}x{}\nSize: {} bytes\n{outcome}",
        image.mime_type,
        display(path, working_directory),
        image.width,
        image.height,
        byte_len
    );
    let image_reference = stored.ok();
    let has_image_artifact = image_reference.is_some();
    let image_artifact = ToolInvocationResult::Artifact {
        artifact: ToolArtifact {
            artifact_id: format!("{tool_call_id}-filesystem-image"),
            producer_plugin_id: FILESYSTEM_PLUGIN_ID.to_owned(),
            schema: "bcode.filesystem.image".to_owned(),
            schema_version: 1,
            tool_call_id: Some(tool_call_id.to_owned()),
            title: Some("Image file".to_owned()),
            metadata: json!({
                "path": path.display().to_string(),
                "mime_type": mime_type,
                "width": image.width,
                "height": image.height,
                "byte_len": byte_len,
            }),
            refs: image_reference.into_iter().collect(),
        },
    };
    ToolInvocationResponse {
        output,
        is_error: false,
        content: vec![ToolResultContent::ImageRef {
            image: ImageRefContent {
                path: path.display().to_string(),
                mime_type: image.mime_type,
                artifact_id: has_image_artifact.then(|| format!("{tool_call_id}-filesystem-image")),
                reference_key: has_image_artifact.then(|| "inline-image".to_owned()),
                metadata: ImageMetadata {
                    width: Some(image.width),
                    height: Some(image.height),
                    byte_len: Some(byte_len),
                    source_path: Some(path.display().to_string()),
                },
            },
        }],
        full_output: None,
        result: Some(image_artifact),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ImageFileMetadata {
    mime_type: String,
    width: u32,
    height: u32,
}

fn image_file_metadata(path: &Path) -> std::io::Result<Option<ImageFileMetadata>> {
    let mut file = std::fs::File::open(path)?;
    let mut header = [0_u8; 32];
    let read = file.read(&mut header)?;
    let Some(mime_type) = sniff_supported_image_mime(&header[..read]) else {
        return Ok(None);
    };
    let Ok((width, height)) = image::image_dimensions(path) else {
        return Ok(None);
    };
    Ok(Some(ImageFileMetadata {
        mime_type: mime_type.to_string(),
        width,
        height,
    }))
}

fn sniff_supported_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn file_change_artifact(
    tool_call_id: &str,
    tool_name: &str,
    summary: &str,
    path: Option<&Path>,
    old_text: &str,
    new_text: &str,
    start_line: Option<u32>,
) -> ToolInvocationResult {
    ToolInvocationResult::Artifact {
        artifact: ToolArtifact {
            artifact_id: format!("{tool_call_id}-filesystem-change"),
            producer_plugin_id: "bcode.filesystem".to_string(),
            schema: "bcode.filesystem.change".to_string(),
            schema_version: 1,
            tool_call_id: Some(tool_call_id.to_string()),
            title: Some("File change".to_string()),
            metadata: json!({
                "tool_name": tool_name,
                "summary": summary,
                "path": path.map(|path| path.display().to_string()),
                "old_text": old_text,
                "new_text": new_text,
                "old_start_line": start_line,
                "new_start_line": start_line,
            }),
            refs: Vec::new(),
        },
    }
}

fn tool_write(
    arguments: serde_json::Value,
    cwd: Option<&Path>,
    tool_call_id: &str,
) -> ToolInvocationResponse {
    match serde_json::from_value::<WriteRequest>(arguments) {
        Ok(mut request) => {
            request.path = resolve_session_path(cwd, &request.path);
            write_file_inner(&request.path, &request.contents).map_or_else(
                |error| tool_io_error(&error),
                |bytes_written| {
                    let summary = format!("wrote {bytes_written} bytes");
                    ToolInvocationResponse {
                        output: write_receipt::model_output(&summary, &request.contents),
                        is_error: false,
                        content: Vec::new(),
                        full_output: None,
                        result: Some(file_change_artifact(
                            tool_call_id,
                            "filesystem.write",
                            &summary,
                            Some(&request.path),
                            "",
                            &request.contents,
                            Some(1),
                        )),
                    }
                },
            )
        }
        Err(error) => tool_json_error(&error),
    }
}

fn tool_edit(
    arguments: serde_json::Value,
    cwd: Option<&Path>,
    tool_call_id: &str,
    max_file_bytes: usize,
    cancelled: &impl Fn() -> bool,
) -> ToolInvocationResponse {
    match serde_json::from_value::<EditRequest>(arguments) {
        Ok(mut request) => {
            request.path = resolve_session_path(cwd, &request.path);
            edit_file_inner(&request, max_file_bytes, cancelled).map_or_else(
                |error| ToolInvocationResponse {
                    output: error,
                    is_error: true,
                    content: Vec::new(),
                    full_output: None,
                    result: None,
                },
                |(replacements, start_line)| {
                    let summary = format!("applied {replacements} replacement");
                    ToolInvocationResponse {
                        output: summary.clone(),
                        is_error: false,
                        content: Vec::new(),
                        full_output: None,
                        result: Some(file_change_artifact(
                            tool_call_id,
                            "filesystem.edit",
                            &summary,
                            Some(&request.path),
                            &request.old_text,
                            &request.new_text,
                            Some(start_line),
                        )),
                    }
                },
            )
        }
        Err(error) => tool_json_error(&error),
    }
}

fn tool_exists(
    arguments: serde_json::Value,
    cwd: Option<&Path>,
    tool_call_id: &str,
) -> ToolInvocationResponse {
    match serde_json::from_value::<ExistsRequest>(arguments) {
        Ok(request) => {
            let path = resolve_session_path(cwd, &request.path);
            let exists = path.exists();
            let output = exists.to_string();
            ToolInvocationResponse {
                output,
                is_error: false,
                content: Vec::new(),
                full_output: None,
                result: Some(filesystem_artifact_result(
                    tool_call_id,
                    "exists",
                    "bcode.filesystem.exists",
                    "Path exists",
                    json!({
                        "path": path.display().to_string(),
                        "exists": exists,
                    }),
                )),
            }
        }
        Err(error) => tool_json_error(&error),
    }
}

async fn tool_list(
    arguments: serde_json::Value,
    cwd: Option<&Path>,
    context: &ProductInvocationContext,
    events: &ToolEventSink,
    tool_call_id: &str,
) -> ToolInvocationResponse {
    let result = match serde_json::from_value::<ListRequest>(arguments) {
        Ok(mut request) => {
            request.path = resolve_session_path(cwd, &request.path);
            let mut progress = ProgressReporter::new(events.clone(), tool_call_id.to_string());
            progress.emit("list: scanning entries").await;
            list_directory(
                &request,
                &context.host,
                context.cancellation.clone(),
                Some(&mut progress),
            )
            .await
            .map_err(serde_json::Error::io)
        }
        Err(error) => Err(error),
    };
    json_tool_response_with_artifact(
        result,
        tool_call_id,
        "list",
        "bcode.filesystem.list",
        "Directory entries",
    )
}

async fn tool_find(
    arguments: serde_json::Value,
    cwd: Option<&Path>,
    context: &ProductInvocationContext,
    events: &ToolEventSink,
    tool_call_id: &str,
) -> ToolInvocationResponse {
    let result = match serde_json::from_value::<FindRequest>(arguments) {
        Ok(mut request) => {
            request.path = resolve_session_path(cwd, &request.path);
            let mut progress = ProgressReporter::new(events.clone(), tool_call_id.to_string());
            progress
                .emit(format!("find: searching for {}", request.pattern))
                .await;
            path_find::find_paths(
                &request,
                &context.host,
                &context.cancellation,
                Some(&mut progress),
            )
            .await
            .map_err(serde_json::Error::io)
        }
        Err(error) => Err(error),
    };
    json_tool_response_with_artifact(
        result,
        tool_call_id,
        "find",
        "bcode.filesystem.find",
        "Path matches",
    )
}

/// What a result says about names that it leaves out by the permission rules.
fn denied_message(denied: usize) -> Option<String> {
    (denied > 0).then(|| {
        format!(
            "left out: {denied} that the permission rules do not let this call read; results are partial"
        )
    })
}

fn skipped(denied: usize) -> BTreeMap<&'static str, usize> {
    (denied > 0)
        .then_some(("denied", denied))
        .into_iter()
        .collect()
}

async fn tool_grep(
    arguments: serde_json::Value,
    cwd: Option<&Path>,
    context: &ProductInvocationContext,
    events: &ToolEventSink,
    tool_call_id: &str,
) -> ToolInvocationResponse {
    let cancellation = &context.cancellation;
    let result = match serde_json::from_value::<GrepRequest>(arguments) {
        Ok(mut request) => {
            request.path = resolve_session_path(cwd, &request.path);
            let mut progress = ProgressReporter::new(events.clone(), tool_call_id.to_string());
            let label = match (request.pattern.as_deref(), request.patterns.as_slice()) {
                (Some(pattern), _) => pattern.to_owned(),
                (None, [single]) => single.clone(),
                (None, many) => format!("{} patterns", many.len()),
            };
            progress.emit(format!("grep: searching for {label}")).await;
            text_search::search_text(&request, &context.host, cancellation, Some(&mut progress))
                .await
                .map_err(serde_json::Error::io)
        }
        Err(error) => Err(error),
    };
    if let Ok(response) = &result
        && !cancellation.is_cancelled()
    {
        emit_grep_context_candidates(response, tool_call_id, events).await;
    }
    // Without indentation, so that `max_bytes` bounds what the model gets.
    let result = result.and_then(|response| {
        Ok((
            serde_json::to_string(&response)?,
            serde_json::to_value(&response)?,
        ))
    });
    json_tool_response(
        result,
        tool_call_id,
        "grep",
        "bcode.filesystem.grep",
        "Text matches",
    )
}

fn grep_context_candidates(
    response: &GrepResponse,
    tool_call_id: &str,
) -> Vec<bcode_session_models::JudgementContextCandidate> {
    use bcode_session_models::{JudgementContextCandidate, JudgementContextSource};
    response
        .matches
        .iter()
        .flatten()
        .take(32)
        .enumerate()
        .filter_map(|(index, found)| {
            let candidate = JudgementContextCandidate {
                id: format!("{tool_call_id}:grep:{index}"),
                source: JudgementContextSource::Search,
                provenance: format!(
                    "filesystem.grep:{tool_call_id}:{}:line:{}",
                    found.path, found.line_number
                ),
                snippet: found.line.clone(),
                // Only the supplemental hit is optional. The explicit search request and
                // its chronological tool response remain mandatory and untouched.
                protected: false,
            };
            candidate.is_valid().then_some(candidate)
        })
        .collect()
}

async fn emit_grep_context_candidates(
    response: &GrepResponse,
    tool_call_id: &str,
    events: &ToolEventSink,
) {
    for candidate in grep_context_candidates(response, tool_call_id) {
        let Ok(payload) = serde_json::to_value(&candidate) else {
            continue;
        };
        let envelope = bcode_tool::ToolContributionEnvelope::new(
            bcode_tool::ToolContributionPlacement::Hidden,
            bcode_tool::ToolContributionEvent {
                invocation_id: tool_call_id.to_owned(),
                contribution_id: candidate.id,
                sequence: 1,
                producer_id: FILESYSTEM_PLUGIN_ID.to_owned(),
                schema: bcode_session_models::JudgementContextCandidate::SCHEMA.to_owned(),
                schema_version: 1,
                operation: bcode_tool::ToolContributionOperation::Upsert,
                persistence: bcode_tool::ToolContributionPersistence::Transient,
                artifact: None,
                payload,
            },
        );
        let _ = tool_events::send(
            events,
            &bcode_tool::TypedToolEvent::ContributionEnvelope(envelope),
        )
        .await;
    }
}

#[cfg(test)]
mod judgement_context_producer_tests {
    use super::*;
    use bcode_plugin_sdk::tool_events::recording;

    fn response(lines: &[&str]) -> GrepResponse {
        GrepResponse {
            matches: Some(
                lines
                    .iter()
                    .enumerate()
                    .map(|(index, line)| GrepMatch {
                        path: "/confined/parser.rs".into(),
                        line_number: index + 1,
                        line: (*line).into(),
                        ..GrepMatch::default()
                    })
                    .collect(),
            ),
            ..GrepResponse::default()
        }
    }

    #[test]
    fn real_search_lines_emit_bounded_transient_correlated_evidence_without_mutating_response() {
        let found = response(&[
            "irrelevant release banner",
            "parser token lookahead regression",
        ]);
        let original = serde_json::to_value(&found).unwrap();
        let (events, recorded) = recording();
        on_this_thread(emit_grep_context_candidates(&found, "call-a", &events));
        let messages = recorded.all();
        assert_eq!(messages.len(), 2);
        for (index, message) in messages.into_iter().enumerate() {
            let bcode_tool::TypedToolEvent::ContributionEnvelope(envelope) = message else {
                panic!("not a contribution envelope: {message:?}");
            };
            let contribution = envelope.contribution;
            assert_eq!(contribution.invocation_id, "call-a");
            assert_eq!(contribution.producer_id, FILESYSTEM_PLUGIN_ID);
            assert_eq!(
                contribution.persistence,
                bcode_tool::ToolContributionPersistence::Transient
            );
            assert_eq!(
                contribution.schema,
                bcode_session_models::JudgementContextCandidate::SCHEMA
            );
            assert_eq!(contribution.schema_version, 1);
            assert!(contribution.artifact.is_none());
            let candidate: bcode_session_models::JudgementContextCandidate =
                serde_json::from_value(contribution.payload).unwrap();
            assert!(candidate.is_valid());
            assert_eq!(
                candidate.snippet,
                found.matches.as_ref().unwrap()[index].line
            );
            assert_eq!(
                candidate.provenance,
                format!(
                    "filesystem.grep:call-a:/confined/parser.rs:line:{}",
                    index + 1
                )
            );
            assert!(!candidate.protected);
        }
        assert_eq!(serde_json::to_value(&found).unwrap(), original);
    }

    #[test]
    fn oversize_and_blank_lines_are_declined_not_truncated_and_candidate_scan_is_bounded() {
        let long = "界".repeat(683);
        assert_eq!(
            grep_context_candidates(&response(&[&long, " "]), "call-a"),
            [] as [bcode_session_models::JudgementContextCandidate; 0]
        );
        let many = response(&["original"; 40]);
        assert_eq!(grep_context_candidates(&many, "call-a").len(), 32);
        assert_eq!(
            grep_context_candidates(&many, &"x".repeat(128)),
            [] as [bcode_session_models::JudgementContextCandidate; 0]
        );
    }

    #[test]
    fn explicit_file_read_retains_original_protocol_content_and_no_optional_copy() {
        let request: ReadRequest =
            serde_json::from_value(json!({"path":"parser.rs", "offset":1, "limit":1})).unwrap();
        let response = text_tool_response(
            Path::new("parser.rs"),
            &request,
            b"required parser evidence\n",
            Path::new("."),
            "explicit-call",
        );
        assert!(!response.is_error);
        assert!(response.output.contains("required parser evidence"));
        assert!(response.result.is_some());
    }
}

fn tool_stat(
    arguments: serde_json::Value,
    cwd: Option<&Path>,
    tool_call_id: &str,
) -> ToolInvocationResponse {
    let result = serde_json::from_value::<StatRequest>(arguments)
        .map(|mut request| {
            request.path = resolve_session_path(cwd, &request.path);
            request
        })
        .and_then(|request| stat_path(&request).map_err(serde_json::Error::io));
    json_tool_response_with_artifact(
        result,
        tool_call_id,
        "stat",
        "bcode.filesystem.stat",
        "Path metadata",
    )
}

fn resolve_session_path(cwd: Option<&Path>, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.map_or_else(|| path.to_path_buf(), |cwd| cwd.join(path))
    }
}

#[derive(Debug)]
struct SearchBudget {
    started: Instant,
    timeout: Duration,
    visited_entries: usize,
    timed_out: bool,
    cancellation: bcode_plugin_sdk::ServiceCancellation,
}

impl SearchBudget {
    fn new(timeout_ms: Option<u64>, cancellation: bcode_plugin_sdk::ServiceCancellation) -> Self {
        Self {
            started: Instant::now(),
            timeout: Duration::from_millis(timeout_ms.unwrap_or(DEFAULT_SEARCH_TIMEOUT_MS)),
            visited_entries: 0,
            timed_out: false,
            cancellation,
        }
    }

    fn check(&mut self) -> bool {
        if self.cancellation.is_cancelled() {
            self.timed_out = true;
            return false;
        }
        if self.started.elapsed() >= self.timeout {
            self.timed_out = true;
            return false;
        }
        true
    }

    fn visit(&mut self) -> bool {
        self.visited_entries = self.visited_entries.saturating_add(1);
        self.check()
    }

    /// Why the search ended early, if it did.
    fn interruption(&self, kind: &str) -> Option<String> {
        self.timed_out.then(|| {
            if self.cancellation.is_cancelled() {
                cancelled_message(kind)
            } else {
                timeout_message(
                    kind,
                    u64::try_from(self.timeout.as_millis()).unwrap_or(u64::MAX),
                )
            }
        })
    }
}

fn cancelled_message(kind: &str) -> String {
    format!("{kind} was cancelled; results are partial")
}

fn timeout_message(kind: &str, timeout_ms: u64) -> String {
    format!("{kind} timed out after {timeout_ms}ms; results are partial")
}

/// List a directory, leaving out what `readable` does not let the call read.
async fn list_directory(
    request: &ListRequest,
    readable: &impl text_search::Readable,
    cancellation: bcode_plugin_sdk::ServiceCancellation,
    mut progress: Option<&mut ProgressReporter>,
) -> Result<ListResponse, std::io::Error> {
    let mut listing = Listing {
        recursive: request.recursive,
        max_entries: request.max_entries.unwrap_or(DEFAULT_LIST_MAX_ENTRIES),
        budget: SearchBudget::new(request.timeout_ms, cancellation),
        readable,
        found: Vec::new(),
        directories: VecDeque::new(),
        entries: Vec::new(),
        limit_reached: false,
        failed: 0,
        denied: 0,
        linked_directories: 0,
    };
    let directory = std::fs::read_dir(&request.path)?;
    if listing.budget.check() {
        listing.collect(directory, progress.as_deref_mut()).await?;
    }
    if let Some(progress) = progress {
        progress
            .emit(format!(
                "list: visited {} entries; retained {}",
                listing.budget.visited_entries,
                listing.entries.len()
            ))
            .await;
    }
    Ok(listing.finish())
}

/// Entries that the host is asked about at once.
const LIST_ADMISSION_BATCH: std::ops::RangeInclusive<usize> = 256..=1024;

/// State of one directory listing. Only a failure to open the listed directory itself is an
/// error; a failure below it is reported next to the entries that could be read.
///
/// A recursive listing goes level by level, so that the host is asked about many entries at once
/// and a limit leaves out the deepest ones.
struct Listing<'a, R> {
    recursive: bool,
    max_entries: usize,
    budget: SearchBudget,
    readable: &'a R,
    /// Entries the host was not asked about yet.
    found: Vec<std::fs::DirEntry>,
    /// Directories to read, with their entries in the result unless those are left out.
    directories: VecDeque<(PathBuf, Option<usize>)>,
    entries: Vec<ListEntry>,
    limit_reached: bool,
    failed: usize,
    denied: usize,
    linked_directories: usize,
}

impl<R: text_search::Readable> Listing<'_, R> {
    async fn collect(
        &mut self,
        root: std::fs::ReadDir,
        mut progress: Option<&mut ProgressReporter>,
    ) -> std::io::Result<()> {
        self.read(root, None, progress.as_deref_mut()).await?;
        while !self.limit_reached && !self.budget.timed_out {
            if self.directories.is_empty() {
                self.admit().await?;
            }
            let Some((path, index)) = self.directories.pop_front() else {
                break;
            };
            match std::fs::read_dir(&path) {
                Ok(directory) => self.read(directory, index, progress.as_deref_mut()).await?,
                Err(error) => self.fail(index, &error),
            }
        }
        self.admit().await
    }

    /// Find the entries of an open directory.
    async fn read(
        &mut self,
        directory: std::fs::ReadDir,
        index: Option<usize>,
        mut progress: Option<&mut ProgressReporter>,
    ) -> std::io::Result<()> {
        let mut failed = false;
        for entry in directory {
            if self.limit_reached || !self.budget.visit() {
                break;
            }
            if let Some(progress) = progress.as_deref_mut() {
                progress
                    .maybe_visited("list", self.budget.visited_entries)
                    .await;
            }
            match entry {
                Ok(entry) => self.found.push(entry),
                Err(error) if !failed => {
                    failed = true;
                    self.fail(index, &error);
                }
                Err(_) => {}
            }
            // One more than there is room for tells whether the limit leaves something out.
            let wanted = self.max_entries.saturating_sub(self.entries.len()) + 1;
            let (least, most) = LIST_ADMISSION_BATCH.into_inner();
            if self.found.len() >= wanted.clamp(least, most) {
                self.admit().await?;
            }
        }
        Ok(())
    }

    fn fail(&mut self, index: Option<usize>, error: &std::io::Error) {
        self.failed = self.failed.saturating_add(1);
        if let Some(index) = index {
            self.entries[index].error = Some(error.to_string());
        }
    }

    /// Add the entries found that the call may read, and count the others. Directories are
    /// entered either way: a rule may allow what is in one that it denies.
    async fn admit(&mut self) -> std::io::Result<()> {
        let found = std::mem::take(&mut self.found);
        if found.is_empty() || self.limit_reached {
            return Ok(());
        }
        let paths = found
            .iter()
            .map(std::fs::DirEntry::path)
            .collect::<Vec<_>>();
        let answers = match self.readable.readable(&paths).await {
            Ok(answers) => answers,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {
                self.budget.timed_out = true;
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        for ((entry, path), readable) in found.into_iter().zip(paths).zip(answers) {
            let file_type = entry.file_type();
            if !readable {
                self.denied = self.denied.saturating_add(1);
                if self.recursive && file_type.is_ok_and(|kind| kind.is_dir()) {
                    self.directories.push_back((path, None));
                }
                continue;
            }
            if self.entries.len() >= self.max_entries {
                self.limit_reached = true;
                break;
            }
            let (kind, error) = match std::fs::metadata(&path) {
                Ok(metadata) => (metadata_kind(&metadata), None),
                Err(error) => ("broken".to_string(), Some(error.to_string())),
            };
            let enter = self.recursive && kind == "directory";
            self.entries.push(ListEntry {
                path: path.display().to_string(),
                kind,
                error,
            });
            if !enter {
                continue;
            }
            // Links are not followed: they may lead back up or out of the listed directory.
            if file_type.is_ok_and(|kind| kind.is_symlink()) {
                self.linked_directories = self.linked_directories.saturating_add(1);
            } else {
                self.directories
                    .push_back((path, Some(self.entries.len() - 1)));
            }
        }
        Ok(())
    }

    fn finish(mut self) -> ListResponse {
        self.entries
            .sort_by(|left, right| left.path.cmp(&right.path));
        let mut notes = Vec::from_iter(self.budget.interruption("list"));
        if self.limit_reached {
            notes.push(format!(
                "list stopped after reaching limit {}; results are partial",
                self.max_entries
            ));
        }
        if self.failed > 0 {
            notes.push(format!(
                "directories that could not be read completely: {}; results are partial",
                self.failed
            ));
        }
        notes.extend(denied_message(self.denied));
        if self.linked_directories > 0 {
            notes.push(format!(
                "symlinked directories that were not entered: {}. List one by passing it as path",
                self.linked_directories
            ));
        }
        ListResponse {
            entries: self.entries,
            backend: "rust".to_string(),
            timed_out: self.budget.timed_out,
            partial: self.budget.timed_out
                || self.limit_reached
                || self.failed > 0
                || self.denied > 0,
            visited_entries: self.budget.visited_entries,
            skipped: skipped(self.denied),
            message: (!notes.is_empty()).then(|| notes.join("\n")),
        }
    }
}

/// The end of an external command and what its output was read into.
struct ExternalCommandOutput<Stdout, Stderr> {
    stdout: Stdout,
    stderr: Stderr,
    exit_code: Option<i32>,
    timed_out: bool,
    cancelled: bool,
}

fn command_exists(command: &str) -> bool {
    Command::new(command)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

/// Run a command until it exits, its timeout passes, or the call is cancelled, while the two
/// readers consume its output on their own threads.
fn run_external_command_with<Stdout, Stderr>(
    mut command: Command,
    timeout_ms: Option<u64>,
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
    read_stdout: impl FnOnce(std::process::ChildStdout) -> std::io::Result<Stdout> + Send + 'static,
    read_stderr: impl FnOnce(std::process::ChildStderr) -> std::io::Result<Stderr> + Send + 'static,
) -> std::io::Result<ExternalCommandOutput<Stdout, Stderr>>
where
    Stdout: Send + 'static,
    Stderr: Send + 'static,
{
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("failed to capture stdout"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| std::io::Error::other("failed to capture stderr"))?;
    let stdout_reader = std::thread::spawn(move || read_stdout(stdout));
    let stderr_reader = std::thread::spawn(move || read_stderr(stderr));
    let timeout = Duration::from_millis(timeout_ms.unwrap_or(DEFAULT_SEARCH_TIMEOUT_MS));
    let started = Instant::now();
    let mut timed_out = false;
    let mut cancelled = false;
    // Short commands are common, so look often at first.
    let mut pause = Duration::from_millis(1);
    let status = loop {
        if cancellation.is_cancelled() {
            cancelled = true;
            break terminate_child_after_timeout(&mut child)?;
        }
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() >= timeout {
            timed_out = true;
            break terminate_child_after_timeout(&mut child)?;
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(10));
    };
    Ok(ExternalCommandOutput {
        stdout: join_reader(stdout_reader)?,
        stderr: join_reader(stderr_reader)?,
        exit_code: status.code(),
        timed_out,
        cancelled,
    })
}

#[cfg(unix)]
fn configure_command_for_timeout(command: &mut Command) {
    command.process_group(0);
}

#[cfg(not(unix))]
const fn configure_command_for_timeout(_command: &mut Command) {}

#[cfg(unix)]
fn terminate_child_after_timeout(child: &mut Child) -> Result<ExitStatus, std::io::Error> {
    let process_group_id = i32::try_from(child.id()).map_err(std::io::Error::other)?;
    // A group nothing in which can be signalled still gets its grace period; whether the
    // command has exited is settled by reaping it below.
    match send_signal_to_process_group(process_group_id, SIGTERM) {
        Err(error) if error.raw_os_error() == Some(EPERM) => {}
        result => result?,
    }
    let grace_started = Instant::now();
    let mut status = None;
    loop {
        if status.is_none() {
            status = child.try_wait()?;
        }
        if status.is_some()
            || grace_started.elapsed() >= Duration::from_millis(TERMINATION_GRACE_MS)
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    match send_signal_to_process_group(process_group_id, SIGKILL) {
        // Darwin answers EPERM, not ESRCH, when every process left in the group has exited
        // but is not yet reaped: a command that finished as its timeout fired, or the
        // pipeline members it leaves behind after the leader is reaped. The command has
        // ended; its status is what remains. A leader still running here really could not
        // be signalled, and waiting for it would hang, so that stays an error.
        Err(error) if error.raw_os_error() == Some(EPERM) => {
            if status.is_none() {
                status = child.try_wait()?;
            }
            status.ok_or(error)
        }
        result => {
            result?;
            status.map_or_else(|| child.wait(), Ok)
        }
    }
}

#[cfg(not(unix))]
fn terminate_child_after_timeout(child: &mut Child) -> Result<ExitStatus, std::io::Error> {
    child.kill()?;
    child.wait()
}

#[cfg(unix)]
const SIGTERM: i32 = 15;
#[cfg(unix)]
const SIGKILL: i32 = 9;
#[cfg(unix)]
const EPERM: i32 = 1;
#[cfg(unix)]
const ESRCH: i32 = 3;

#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

#[cfg(unix)]
fn send_signal_to_process_group(process_group_id: i32, signal: i32) -> Result<(), std::io::Error> {
    let target = process_group_id
        .checked_neg()
        .ok_or_else(|| std::io::Error::other("process group id cannot be negated"))?;
    // SAFETY: `kill` targets the process group created by `CommandExt::process_group(0)`.
    let result = unsafe { kill(target, signal) };
    if result == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(ESRCH) {
        return Ok(());
    }
    Err(error)
}

fn join_reader<T>(
    handle: std::thread::JoinHandle<Result<T, std::io::Error>>,
) -> Result<T, std::io::Error> {
    handle
        .join()
        .map_err(|_| std::io::Error::other("output reader thread panicked"))?
}

fn metadata_kind(metadata: &std::fs::Metadata) -> String {
    if metadata.is_dir() {
        "directory".to_string()
    } else if metadata.is_file() {
        "file".to_string()
    } else {
        "other".to_string()
    }
}

fn stat_path(request: &StatRequest) -> Result<StatResponse, std::io::Error> {
    match std::fs::metadata(&request.path) {
        Ok(metadata) => Ok(StatResponse {
            exists: true,
            kind: metadata_kind(&metadata),
            len: metadata.is_file().then_some(metadata.len()),
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(StatResponse {
            exists: false,
            kind: "missing".to_string(),
            len: None,
        }),
        Err(error) => Err(error),
    }
}

fn write_file_inner(path: &std::path::Path, contents: &str) -> Result<usize, std::io::Error> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, contents.as_bytes())?;
    Ok(contents.len())
}

fn edit_file_inner(
    request: &EditRequest,
    max_file_bytes: usize,
    cancelled: &impl Fn() -> bool,
) -> Result<(usize, u32), String> {
    let contents = batch_request::read_bounded_utf8_file(&request.path, max_file_bytes, cancelled)?;
    let matches = contents.matches(&request.old_text).count();
    if matches != 1 {
        return Err(format!(
            "old_text must match exactly once, found {matches} matches"
        ));
    }
    let output_bytes = contents
        .len()
        .checked_sub(request.old_text.len())
        .and_then(|bytes| bytes.checked_add(request.new_text.len()));
    let format_output_limit = || {
        let subject = output_bytes.map_or_else(
            || format!("edited result exceeds {max_file_bytes} bytes"),
            |bytes| format!("edited result is {bytes} bytes"),
        );
        batch_request::single_file_limit_exceeded(&subject, max_file_bytes)
    };
    // Retain legacy empty-search behavior for the existing single-edit interface.
    let (updated, match_offset) = if request.old_text.is_empty() {
        if output_bytes.is_none_or(|bytes| bytes > max_file_bytes) {
            return Err(format_output_limit());
        }
        if cancelled() {
            return Err("edit cancelled before mutation".to_owned());
        }
        (
            contents.replacen(&request.old_text, &request.new_text, 1),
            0,
        )
    } else {
        replacement::replace_snapshot_cancellable(
            &contents,
            &[(&request.old_text, &request.new_text)],
            max_file_bytes,
            true,
            cancelled,
        )
        .map_err(|error| {
            if error.starts_with("replacement output exceeds")
                || error == "replacement allocation exceeds byte budget"
                || error.ends_with("output size overflow")
            {
                format_output_limit()
            } else {
                error
            }
        })?
    };
    if cancelled() {
        return Err("edit cancelled before mutation".to_owned());
    }
    let start_line = u32::try_from(
        contents[..match_offset]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count(),
    )
    .unwrap_or(u32::MAX)
    .saturating_add(1);
    std::fs::write(&request.path, updated.as_bytes()).map_err(|error| error.to_string())?;
    Ok((1, start_line))
}

const fn tool_error(output: String) -> ToolInvocationResponse {
    ToolInvocationResponse {
        output,
        is_error: true,
        content: Vec::new(),
        full_output: None,
        result: None,
    }
}

fn tool_io_error(error: &std::io::Error) -> ToolInvocationResponse {
    ToolInvocationResponse {
        output: error.to_string(),
        is_error: true,
        content: Vec::new(),
        full_output: None,
        result: None,
    }
}

fn tool_json_error(error: &serde_json::Error) -> ToolInvocationResponse {
    ToolInvocationResponse {
        output: error.to_string(),
        is_error: true,
        content: Vec::new(),
        full_output: None,
        result: None,
    }
}

fn json_tool_response_with_artifact<T>(
    result: Result<T, serde_json::Error>,
    tool_call_id: &str,
    artifact_suffix: &str,
    schema: &str,
    title: &str,
) -> ToolInvocationResponse
where
    T: Serialize,
{
    json_tool_response(
        result.and_then(|value| {
            let payload = serde_json::to_value(&value)?;
            let output = serde_json::to_string_pretty(&value)?;
            Ok((output, payload))
        }),
        tool_call_id,
        artifact_suffix,
        schema,
        title,
    )
}

/// Answer with the text for the model and the payload of the artifact.
fn json_tool_response(
    result: Result<(String, serde_json::Value), serde_json::Error>,
    tool_call_id: &str,
    artifact_suffix: &str,
    schema: &str,
    title: &str,
) -> ToolInvocationResponse {
    match result {
        Ok((output, payload)) => ToolInvocationResponse {
            output,
            is_error: false,
            content: Vec::new(),
            full_output: None,
            result: Some(filesystem_artifact_result(
                tool_call_id,
                artifact_suffix,
                schema,
                title,
                payload,
            )),
        },
        Err(error) => ToolInvocationResponse {
            output: error.to_string(),
            is_error: true,
            content: Vec::new(),
            full_output: None,
            result: None,
        },
    }
}

fn filesystem_artifact_result(
    tool_call_id: &str,
    artifact_suffix: &str,
    schema: &str,
    title: &str,
    payload: serde_json::Value,
) -> ToolInvocationResult {
    ToolInvocationResult::Artifact {
        artifact: ToolArtifact {
            artifact_id: format!("{tool_call_id}-filesystem-{artifact_suffix}"),
            producer_plugin_id: FILESYSTEM_PLUGIN_ID.to_string(),
            schema: schema.to_string(),
            schema_version: 1,
            tool_call_id: Some(tool_call_id.to_string()),
            title: Some(title.to_string()),
            metadata: payload,
            refs: Vec::new(),
        },
    }
}

fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    #[cfg(feature = "tui")]
    let registrations = bcode_plugin_sdk::definition::ProductRegistrations {
        frontend: Some(filesystem_tui_registry),
        ..bcode_plugin_sdk::definition::ProductRegistrations::default()
    };
    #[cfg(not(feature = "tui"))]
    let registrations = bcode_plugin_sdk::definition::ProductRegistrations::default();
    registrations
}

/// This plugin's product manifest, for hosts that register it without its source tree.
pub const PLUGIN_MANIFEST: &str = include_str!("../bcode-plugin.toml");

/// The filesystem plugin's definition with composer path search's `timeout_ms` budget
/// measured on `C`.
fn definition_on<C: path_search::SearchClock + Default + 'static>()
-> bcode_plugin_sdk::definition::PluginDefinition {
    static SERVICES: &[bmux_plugin_sdk::ServiceInterfaceDescriptor] = &[
        bcode_tool::contract::SERVICE_DESCRIPTOR,
        bcode_filesystem_models::contract::SERVICE_DESCRIPTOR,
    ];
    static PACKAGES: &[&str] = &[
        bcode_tool::bpdl::SERVICE_PACKAGES,
        bcode_filesystem_models::bpdl::SERVICE_PACKAGES,
    ];
    bcode_plugin_sdk::definition::declared_plugin_definition_with_frontend::<FilesystemPluginOn<C>>(
        PLUGIN_MANIFEST,
        SERVICES,
        PACKAGES,
        product_registrations(),
    )
    .expect("embedded Bcode plugin declaration must be valid")
}

/// This crate's plugin definition (inert until the host creates an instance).
///
/// # Panics
/// Panics when the embedded declaration is invalid.
#[must_use]
pub fn plugin_definition() -> bcode_plugin_sdk::definition::PluginDefinition {
    definition_on::<path_search::SystemClock>()
}
bcode_plugin_sdk::__shared::packaged_entry!(plugin_definition);

/// This plugin with its composer path search's `timeout_ms` budget measured on `C`
/// instead of the system clock, for hosts and tests that decide when time passes.
///
/// # Panics
/// Panics when the embedded declaration is invalid.
#[must_use]
pub fn plugin_definition_with_search_clock<C: path_search::SearchClock + Default + 'static>()
-> bcode_plugin_sdk::definition::PluginDefinition {
    definition_on::<C>()
}

/// The terminal visual adapters for this plugin's file-change, request, draft and result
/// visuals.
#[cfg(feature = "tui")]
#[must_use]
pub fn filesystem_tui_registry() -> bcode_plugin_sdk::tui::PluginTuiRegistry {
    let mut registry = bcode_plugin_sdk::tui::PluginTuiRegistry::default();
    registry.register_visual_adapter(
        ["filesystem-change-card", "filesystem-batch-card"],
        Box::new(file_change_tui::FileChangeTuiVisualAdapter::default()),
    );
    registry.register_visual_adapter(
        [
            "filesystem-write-request-draft",
            "filesystem-edit-request-draft",
            "filesystem-multi-edit-request-draft",
            "filesystem-request-card",
            "filesystem-read-card",
            "filesystem-image-card",
            "filesystem-exists-card",
            "filesystem-list-card",
            "filesystem-find-card",
            "filesystem-grep-card",
            "filesystem-stat-card",
            "filesystem-artifact-metadata-card",
            "filesystem-artifact-read-card",
            "filesystem-artifact-grep-card",
        ],
        Box::<filesystem_tui::FilesystemTuiVisualAdapter>::default(),
    );
    registry
}

#[cfg(test)]
mod tests {
    #[test]
    fn file_read_digest_covers_hidden_bytes_and_distinguishes_newlines() {
        use sha2::Digest;
        let request = super::ReadRequest {
            path: "fixture.txt".into(),
            offset: Some(1),
            line_offset_bytes: None,
            limit: Some(1),
        };
        let mut observed = Vec::new();
        for bytes in [
            b"line\nrest\n".as_slice(),
            b"line\r\nrest\r\n".as_slice(),
            b"line\nchanged\n".as_slice(),
        ] {
            let response = super::text_tool_response(
                std::path::Path::new("fixture.txt"),
                &request,
                bytes,
                std::path::Path::new("."),
                "read",
            );
            let digest = hex::encode(sha2::Sha256::digest(bytes));
            assert!(!response.is_error);
            assert!(response.output.contains(&digest));
            assert!(response.output.starts_with("line\n"));
            observed.push(digest);
        }
        assert_ne!(observed[0], observed[1]);
        assert_ne!(observed[0], observed[2]);
    }

    use super::*;
    use bcode_plugin_sdk::tool_events::recording;
    /// Answers by a function which paths a call may read.
    pub struct Answers<F>(pub F);

    impl<F: Fn(&[PathBuf]) -> std::io::Result<Vec<bool>> + Sync> text_search::Readable for Answers<F> {
        fn readable(
            &self,
            paths: &[PathBuf],
        ) -> impl Future<Output = std::io::Result<Vec<bool>>> + Send {
            std::future::ready((self.0)(paths))
        }
    }

    /// The output of `work`, which waits for nothing: its host answers at once.
    pub fn settled<T>(work: impl Future<Output = T>) -> T {
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        match std::pin::pin!(work).poll(&mut context) {
            std::task::Poll::Ready(output) => output,
            std::task::Poll::Pending => panic!("the work waits"),
        }
    }

    /// Source parts answered by a function.
    struct Parts<F>(std::sync::Mutex<F>);

    impl<F: FnMut(usize, &[u8]) -> serde_json::Value + Send> super::SourceParts for Parts<F> {
        fn write(
            &self,
            part: usize,
            bytes: &[u8],
        ) -> impl Future<Output = serde_json::Value> + Send {
            std::future::ready(self.0.lock().expect("parts")(part, bytes))
        }
    }

    fn retain_source_parts(
        bytes: &[u8],
        write: impl FnMut(usize, &[u8]) -> serde_json::Value + Send,
    ) -> serde_json::Value {
        settled(super::retain_source_parts(
            bytes,
            &Parts(std::sync::Mutex::new(write)),
        ))
    }

    fn invoke_tool_with_captured_presentations(
        tool_call_id: &str,
        name: &str,
        arguments: serde_json::Value,
        workspace_root: &Path,
    ) -> (
        ToolInvocationResponse,
        Vec<bcode_tool::ToolPresentationUpdate>,
    ) {
        invoke_configured_tool(
            tool_call_id,
            name,
            arguments,
            workspace_root,
            serde_json::Value::Null,
        )
    }

    fn invoke_configured_tool(
        tool_call_id: &str,
        name: &str,
        arguments: serde_json::Value,
        workspace_root: &Path,
        config: serde_json::Value,
    ) -> (
        ToolInvocationResponse,
        Vec<bcode_tool::ToolPresentationUpdate>,
    ) {
        let (events, recorded) = recording();
        let context = bcode_plugin_sdk::ProductInvocationContext {
            config: bcode_plugin_sdk::PluginConfigContext {
                config,
                ..bcode_plugin_sdk::PluginConfigContext::default()
            },
            ..Default::default()
        };
        let prepared = prepare_tool(
            &bcode_tool::ToolPreparationRequest {
                invocation: bcode_tool::ToolInvocationDescriptor {
                    invocation_id: tool_call_id.to_owned(),
                    tool_name: name.to_owned(),
                    arguments: arguments.clone(),
                },
                host_context: workspace_context(workspace_root),
            },
            tool_definitions(),
            filesystem_policy_operation,
        )
        .expect("tool preparation");
        let response = settled(invoke_tool(
            &context,
            &events,
            &ToolInvocationRequest {
                tool_call_id: tool_call_id.to_owned(),
                name: name.to_owned(),
                arguments,
                preparation_descriptor: prepared.descriptor,
            },
        ));
        (response, recorded.presentations())
    }

    #[test]
    #[cfg(unix)]
    fn service_batch_validation_failure_preserves_every_target() {
        let root = temp_dir("batch-service-invalid-tail");
        let first = root.join("first.txt");
        let second = root.join("second.txt");
        std::fs::write(&first, "alpha\r\n").unwrap();
        std::fs::write(&second, "beta\n").unwrap();
        let (response, updates) = invoke_tool_with_captured_presentations(
            "batch-invalid",
            "filesystem.multi_edit",
            json!({"files":[
                {"path":first,"edits":[{"old_text":"alpha","new_text":"changed"}]},
                {"path":second,"edits":[{"old_text":"missing","new_text":"changed"}]}
            ]}),
            &root,
        );
        assert!(response.is_error);
        assert_eq!(std::fs::read(&first).unwrap(), b"alpha\r\n");
        assert_eq!(std::fs::read(&second).unwrap(), b"beta\n");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 2);
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[1].schema, "bcode.filesystem.result");
        assert_eq!(updates[1].payload["is_error"], true);
    }

    #[test]
    #[cfg(unix)]
    fn batch_and_independent_single_edits_produce_identical_bytes() {
        let root = temp_dir("batch-single-comparison");
        // Representative source, escaped configuration, and mixed-newline Unicode text.
        for (index, (original, edits)) in [
            (
                "fn old() { old_helper(); }\n",
                [("fn old", "fn new"), ("old_helper", "new_helper")],
            ),
            (
                "{\"path\":\"C:\\\\old\",\"enabled\":false}\n",
                [("old", "new"), ("false", "true")],
            ),
            (
                "\u{feff}日本語\r\nalpha\nbeta",
                [("alpha", "α"), ("beta", "β")],
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let batch_path = root.join(format!("batch-{index}"));
            let single_path = root.join(format!("single-{index}"));
            std::fs::write(&batch_path, original).unwrap();
            std::fs::write(&single_path, original).unwrap();
            let replacements: Vec<_> = edits
                .iter()
                .map(|(old, new)| json!({"old_text":old,"new_text":new}))
                .collect();
            let (batch, _) = invoke_tool_with_captured_presentations(
                "comparison-batch",
                "filesystem.multi_edit",
                json!({"files":[{"path":batch_path,"edits":replacements}]}),
                &root,
            );
            assert!(!batch.is_error, "{}", batch.output);
            let mut expected = original.to_owned();
            for (old, new) in edits {
                let (single, _) = invoke_tool_with_captured_presentations(
                    "comparison-single",
                    "filesystem.edit",
                    json!({"path":single_path,"old_text":old,"new_text":new}),
                    &root,
                );
                assert!(!single.is_error, "{}", single.output);
                expected = expected.replace(old, new);
            }
            assert_eq!(std::fs::read(&batch_path).unwrap(), expected.as_bytes());
            assert_eq!(std::fs::read(&single_path).unwrap(), expected.as_bytes());
        }
    }

    #[test]
    #[cfg(unix)]
    fn multi_edit_applies_configured_snapshot_limits() {
        let root = temp_dir("batch-configured-limit");
        let path = root.join("large.txt");
        let original = format!("head\n{}tail\n", "x".repeat(2048));
        std::fs::write(&path, &original).unwrap();
        let arguments =
            json!({"files":[{"path":path,"edits":[{"old_text":"head","new_text":"HEAD"}]}]});
        let (refused, _) = invoke_configured_tool(
            "batch-limited",
            "filesystem.multi_edit",
            arguments.clone(),
            &root,
            json!({"multi_edit":{"max_file_bytes":1024}}),
        );
        assert!(refused.is_error);
        assert!(
            refused.output.contains("per-file limit of 1024 bytes"),
            "{}",
            refused.output
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        let (applied, _) = invoke_configured_tool(
            "batch-default",
            "filesystem.multi_edit",
            arguments,
            &root,
            serde_json::Value::Null,
        );
        assert!(!applied.is_error, "{}", applied.output);
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .starts_with("HEAD\n")
        );
    }

    #[test]
    fn edit_applies_configured_and_default_snapshot_limits() {
        let root = temp_dir("edit-configured-limit");
        let path = root.join("large.txt");
        let original = format!("head\n{}tail\n", "x".repeat(2048));
        std::fs::write(&path, &original).unwrap();
        let arguments = json!({
            "path": path,
            "old_text": "head",
            "new_text": "HEAD",
        });

        // Target file larger than configured max_file_bytes is refused without modifying disk.
        let (refused, _) = invoke_configured_tool(
            "edit-file-limited",
            "filesystem.edit",
            arguments.clone(),
            &root,
            json!({"multi_edit": {"max_file_bytes": 1024}}),
        );
        assert!(refused.is_error);
        assert!(
            refused.output.contains("per-file limit of 1024 bytes"),
            "{}",
            refused.output
        );
        assert!(
            refused
                .output
                .contains("[plugins.config.\"bcode.filesystem\".multi_edit] max_file_bytes"),
            "{}",
            refused.output
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

        // Invalid configuration is refused cleanly.
        let (invalid_cfg, _) = invoke_configured_tool(
            "edit-invalid-limit",
            "filesystem.edit",
            arguments.clone(),
            &root,
            json!({"multi_edit": {"max_file_bytes": 0}}),
        );
        assert!(invalid_cfg.is_error);
        assert!(
            invalid_cfg.output.contains("must be positive"),
            "{}",
            invalid_cfg.output
        );

        // Exact boundary (file length == max_file_bytes, output length == max_file_bytes) succeeds.
        let exact_limit = original.len();
        let (applied_custom, _) = invoke_configured_tool(
            "edit-exact-custom-limit",
            "filesystem.edit",
            arguments,
            &root,
            json!({"multi_edit": {"max_file_bytes": exact_limit}}),
        );
        assert!(!applied_custom.is_error, "{}", applied_custom.output);
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .starts_with("HEAD\n")
        );

        // Default limit (16 MiB) succeeds on a normal file.
        let (applied_default, _) = invoke_configured_tool(
            "edit-default-limit",
            "filesystem.edit",
            json!({
                "path": path,
                "old_text": "HEAD",
                "new_text": "head",
            }),
            &root,
            serde_json::Value::Null,
        );
        assert!(!applied_default.is_error, "{}", applied_default.output);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn edit_refuses_output_exceeding_max_file_bytes() {
        let root = temp_dir("edit-output-limit");
        let path = root.join("grow.txt");
        let original = "hello world";
        std::fs::write(&path, original).unwrap();

        let (refused, _) = invoke_configured_tool(
            "edit-output-limited",
            "filesystem.edit",
            json!({
                "path": path,
                "old_text": "world",
                "new_text": "x".repeat(64),
            }),
            &root,
            json!({"multi_edit": {"max_file_bytes": 32}}),
        );
        assert!(refused.is_error);
        assert!(
            refused.output.contains("edited result is 70 bytes"),
            "{}",
            refused.output
        );
        assert!(
            refused.output.contains("per-file limit of 32 bytes"),
            "{}",
            refused.output
        );
        assert!(
            refused
                .output
                .contains("[plugins.config.\"bcode.filesystem\".multi_edit] max_file_bytes"),
            "{}",
            refused.output
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

        // Legacy empty-search insertion on an empty file is also bounded by max_file_bytes.
        let empty_path = root.join("empty.txt");
        std::fs::write(&empty_path, "").unwrap();
        let (refused_empty, _) = invoke_configured_tool(
            "edit-empty-output-limited",
            "filesystem.edit",
            json!({
                "path": empty_path,
                "old_text": "",
                "new_text": "y".repeat(33),
            }),
            &root,
            json!({"multi_edit": {"max_file_bytes": 32}}),
        );
        assert!(refused_empty.is_error);
        assert!(
            refused_empty.output.contains("edited result is 33 bytes"),
            "{}",
            refused_empty.output
        );
        assert!(
            refused_empty.output.contains("per-file limit of 32 bytes"),
            "{}",
            refused_empty.output
        );
        assert_eq!(std::fs::read_to_string(&empty_path).unwrap(), "");

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    #[cfg(unix)]
    fn listed_multi_edit_prepares_and_invokes_with_batch_presentation() {
        let list = list_tools();
        assert!(
            list.tools
                .iter()
                .any(|tool| tool.name == "filesystem.multi_edit")
        );
        let root = temp_dir("batch-service-chain");
        let first = root.join("first.txt");
        let second = root.join("second.txt");
        std::fs::write(&first, "alpha beta").unwrap();
        std::fs::write(&second, "gamma").unwrap();
        let (response, updates) = invoke_tool_with_captured_presentations(
            "batch-chain",
            "filesystem.multi_edit",
            json!({"files":[
                {"path":first,"edits":[{"old_text":"beta","new_text":"B"},{"old_text":"alpha","new_text":"A"}]},
                {"path":second,"edits":[{"old_text":"gamma","new_text":"G"}]}
            ]}),
            &root,
        );
        assert!(!response.is_error, "{}", response.output);
        assert_eq!(std::fs::read_to_string(first).unwrap(), "A B");
        assert_eq!(std::fs::read_to_string(second).unwrap(), "G");
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[1].schema, "bcode.filesystem.batch");
        assert_eq!(updates[1].payload["files"][1]["status"], "committed");
        let previews = &updates[1].payload["files"][0]["edit_previews"];
        assert_eq!(previews["version"], 1);
        assert_eq!(previews["edits"][0]["old_text"], "beta");
        assert_eq!(previews["edits"][0]["new_text"], "B");
        assert_eq!(previews["edits"][1]["old_text"], "alpha");
        assert!(!response.output.contains("edit_previews"));
    }

    #[test]
    fn filesystem_write_and_edit_services_replace_request_with_file_change() {
        let root = temp_dir("service-presentation-chain");
        let path = root.join("src/lib.rs");
        for (tool_call_id, name, arguments, expected_old, expected_new) in [
            (
                "call-write",
                "filesystem.write",
                json!({"path": path, "contents": "before\n"}),
                "",
                "before\n",
            ),
            (
                "call-edit",
                "filesystem.edit",
                json!({"path": path, "old_text": "before\n", "new_text": "after\n"}),
                "before\n",
                "after\n",
            ),
        ] {
            let (response, updates) =
                invoke_tool_with_captured_presentations(tool_call_id, name, arguments, &root);
            assert!(!response.is_error, "{}", response.output);
            assert_eq!(updates.len(), 2);
            assert_eq!(updates[0].schema, FILESYSTEM_REQUEST_SCHEMA);
            assert_eq!(updates[0].payload["operation"], name);
            assert_eq!(updates[1].schema, "bcode.filesystem.change");
            assert_eq!(updates[1].payload["old_text"], expected_old);
            assert_eq!(updates[1].payload["new_text"], expected_new);
            assert!(updates.iter().all(|update| {
                update.invocation_id == tool_call_id
                    && update.identity == bcode_tool::ToolPresentationIdentity::Primary
                    && update.generation == 0
            }));
            assert_eq!(
                updates
                    .iter()
                    .map(|update| update.revision)
                    .collect::<Vec<_>>(),
                vec![1, 2]
            );
        }
    }

    #[test]
    #[cfg(feature = "tui")]
    fn registered_batch_adapter_is_reachable() {
        let registry = filesystem_tui_registry();
        assert!(
            registry.supports_visual_adapter("filesystem-batch-card", "bcode.filesystem.batch")
        );
        assert!(
            registry.supports_visual_adapter("filesystem-change-card", "bcode.filesystem.change")
        );
        assert!(!registry.supports_visual_adapter("filesystem-batch-card", "unrelated.schema"));
    }

    #[test]
    #[cfg(feature = "tui")]
    fn registered_multi_edit_draft_projects_incomplete_arguments() {
        let registry = filesystem_tui_registry();
        let context = bcode_plugin_sdk::tui::PluginTuiVisualRenderContext::new(
            80,
            bcode_plugin_sdk::tui::PluginTuiDiffLayout::Unified,
            None,
        );
        let preview = r#"{"files":[{"path":"first.rs","edits":[{"old_text":"original","new_text":"replacement"}]},{"path":"second.rs","edits":[{"new_text":"arriving"#;
        let projection = registry
            .render_visual(
                "filesystem-multi-edit-request-draft",
                "bcode.filesystem.request-draft.multi-edit",
                &json!({"preview": preview, "argument_bytes": preview.len()}),
                &context,
                None,
            )
            .map(|visual| visual.projection)
            .expect("registered draft adapter must produce a projection, not fallback");
        let rendered = projection
            .rows
            .iter()
            .flat_map(|line| line.spans.iter())
            .map(|span| span.content.as_str())
            .collect::<String>();
        for expected in [
            "first.rs",
            "second.rs",
            "original",
            "replacement",
            "arriving",
            "not applied",
        ] {
            assert!(
                rendered.contains(expected),
                "missing {expected}: {rendered}"
            );
        }
    }

    #[test]
    fn multipart_retention_stops_on_failure_without_claiming_partial_success() {
        for reason in [
            "cancelled",
            "storage_failure",
            "bridge_unavailable",
            "size_limit",
        ] {
            let mut calls = Vec::new();
            let result = retain_source_parts(b"abcdef", |index, bytes| {
                calls.push((index, bytes.to_vec()));
                match index {
                    0 => json!({"unavailable":true,"reason":"size_limit","max_bytes":2}),
                    1 => json!({"byte_len":2,"reference":{"uri":"artifact://first"}}),
                    2 => json!({"unavailable":true,"reason":reason}),
                    _ => panic!("must stop after the first failed part"),
                }
            });
            assert_eq!(result, json!({"unavailable":true,"reason":reason}));
            assert_eq!(
                calls,
                vec![
                    (0, b"abcdef".to_vec()),
                    (1, b"ab".to_vec()),
                    (2, b"cd".to_vec())
                ]
            );
        }
    }

    #[test]
    fn multipart_retention_rejects_invalid_or_excessive_partitioning() {
        for limit in [json!(0), json!(1), json!(null), json!("invalid")] {
            let mut calls = 0;
            let failure = json!({"unavailable":true,"reason":"size_limit","max_bytes":limit});
            let result = retain_source_parts(&[0; 65], |_, _| {
                calls += 1;
                failure.clone()
            });
            assert_eq!(calls, 1);
            assert_eq!(result, failure);
        }
        let mut calls = 0;
        let result = retain_source_parts(&[0; 64], |index, bytes| {
            calls += 1;
            if index == 0 {
                json!({"unavailable":true,"reason":"size_limit","max_bytes":1})
            } else {
                json!({"byte_len":bytes.len(),"reference":{"uri":format!("artifact://{index}")}})
            }
        });
        assert_eq!(calls, 65);
        assert_eq!(result["parts"].as_array().unwrap().len(), 64);
        assert_eq!(result["byte_len"], 64);
    }

    #[test]
    fn retained_sources_split_at_host_limit_without_losing_utf8_bytes() {
        let bytes = "🙂abc".repeat(10).into_bytes();
        let mut stored = Vec::new();
        let retained = retain_source_parts(&bytes, |index, part| {
            if part.len() > 5 {
                return json!({"unavailable":true,"reason":"size_limit","max_bytes":5});
            }
            stored.extend_from_slice(part);
            json!({"artifact_id":index.to_string(),"byte_len":part.len(),"reference":{"uri":format!("artifact://{index}")}})
        });
        assert_eq!(stored, bytes);
        assert_eq!(retained["byte_len"], bytes.len());
        for (index, part) in retained["parts"].as_array().unwrap().iter().enumerate() {
            assert_eq!(part["offset"], index * 5);
        }
    }

    #[test]
    fn retained_source_failures_are_bounded_and_secret_safe() {
        assert_eq!(
            super::retained_source_value(ArtifactOutcome::TooLarge { max_bytes: 1024 }),
            json!({"unavailable":true,"reason":"size_limit","max_bytes":1024})
        );
        assert_eq!(
            super::retained_source_value(ArtifactOutcome::Cancelled),
            json!({"unavailable":true,"reason":"cancelled"})
        );
        assert_eq!(
            super::retained_source_value(ArtifactOutcome::Failed {
                code: "private-code".to_owned(),
                message: "secret".repeat(10000)
            }),
            json!({"unavailable":true,"reason":"storage_failure"})
        );
    }

    #[test]
    fn batch_retained_sources_use_standard_artifact_references() {
        let outcome = json!({"version":1,"files":[{"path":"large.rs","status":"committed","change":{"omitted":true,"retained":{
            "old":{"artifact_id":"old-id","byte_len":20000,"reference":{"uri":"bcode-artifact://invocation/test/old"}},
            "new":{"unavailable":true}
        }}}]});
        let ToolInvocationResult::Artifact { artifact } = batch_outcome_artifact("test", outcome)
        else {
            panic!("artifact expected")
        };
        assert_eq!(artifact.refs.len(), 1);
        assert_eq!(artifact.refs[0].key, "file-0-old");
        assert_eq!(artifact.refs[0].byte_len, Some(20000));
        assert_eq!(
            artifact.refs[0].storage_uri.as_deref(),
            Some("bcode-artifact://invocation/test/old")
        );
        assert_eq!(artifact.metadata["files"][0]["status"], "committed");
    }

    #[test]
    fn batch_response_publishes_versioned_outcomes() {
        let (events, recorded) = recording();
        let mut presentation = PrimaryPresentationPublisher::with_limits_and_cancellation(
            events,
            "batch-call",
            FILESYSTEM_PLUGIN_ID,
            FILESYSTEM_REQUEST_SCHEMA,
            1,
            bcode_tool::ToolPresentationRetention::RetainLatest,
            bcode_plugin_sdk::TransientProgressLimits::default(),
            bcode_plugin_sdk::ServiceCancellation::default(),
        );
        let outcome = json!({"version":1,"is_error":true,"files":[{"path":"target","status":"unknown","error":"inspect before retrying","change":null}]});
        let response = batch_tool_response(Ok(outcome), "batch-call");
        assert!(response.is_error);
        on_this_thread(publish_filesystem_result_presentation(
            &mut presentation,
            &response,
        ));
        let updates = recorded.presentations();
        assert_eq!(updates.len(), 1);
        let update = &updates[0];
        assert_eq!(update.schema, "bcode.filesystem.batch");
        assert_eq!(update.revision, 1);
    }

    #[test]
    fn filesystem_primary_presentation_replaces_request_with_file_change() {
        let (events, recorded) = recording();
        let mut presentation = PrimaryPresentationPublisher::with_limits_and_cancellation(
            events,
            "call-1",
            FILESYSTEM_PLUGIN_ID,
            FILESYSTEM_REQUEST_SCHEMA,
            1,
            bcode_tool::ToolPresentationRetention::RetainLatest,
            bcode_plugin_sdk::TransientProgressLimits::default(),
            bcode_plugin_sdk::ServiceCancellation::default(),
        );
        settled(presentation.replace(&filesystem_request_payload(
            "filesystem.write",
            &json!({"path": "new.rs", "contents": "fn main() {}"}),
        )))
        .expect("request presentation");
        let response = ToolInvocationResponse {
            output: "wrote 12 bytes".to_owned(),
            is_error: false,
            content: Vec::new(),
            full_output: None,
            result: Some(file_change_artifact(
                "call-1",
                "filesystem.write",
                "wrote 12 bytes",
                Some(Path::new("new.rs")),
                "",
                "fn main() {}",
                Some(1),
            )),
        };
        on_this_thread(publish_filesystem_result_presentation(
            &mut presentation,
            &response,
        ));

        let updates = recorded.presentations();
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[0].revision, 1);
        assert_eq!(updates[0].schema, FILESYSTEM_REQUEST_SCHEMA);
        assert_eq!(updates[1].revision, 2);
        assert_eq!(updates[1].schema, "bcode.filesystem.change");
        assert_eq!(updates[1].payload["new_text"], "fn main() {}");
        assert!(updates.iter().all(|update| {
            update.identity == bcode_tool::ToolPresentationIdentity::Primary
                && update.retention == bcode_tool::ToolPresentationRetention::RetainLatest
        }));
    }

    #[test]
    fn filesystem_requests_use_durable_generic_contributions_without_legacy_visuals() {
        let arguments = serde_json::json!({"path": "src/lib.rs", "offset": 2});
        let payload = filesystem_request_payload("filesystem.read", &arguments);
        assert_eq!(payload["operation"], "filesystem.read");
        assert_eq!(payload["path"], "src/lib.rs");
        let write_arguments = serde_json::json!({"path": "new.rs", "contents": "fn main() {}"});
        let write = filesystem_request_payload("filesystem.write", &write_arguments);
        assert_eq!(write["operation"], "filesystem.write");
        assert_eq!(write["contents"], "fn main() {}");
    }

    #[test]
    fn filesystem_catalog_preparation_accepts_missing_resources() {
        for definition in tool_definitions() {
            let request = bcode_tool::ToolPreparationRequest {
                invocation: bcode_tool::ToolInvocationDescriptor {
                    invocation_id: "catalog".to_owned(),
                    tool_name: definition.name.clone(),
                    arguments: serde_json::Value::Null,
                },
                host_context: Vec::new(),
            };
            filesystem_policy_operation(&request, &definition)
                .expect("catalog policy preparation should remain total");
        }
    }

    fn workspace_context(path: &Path) -> Vec<bcode_tool::ToolHostContextEntry> {
        vec![bcode_tool::ToolHostContextEntry {
            schema: bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA.to_owned(),
            schema_version: bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION,
            payload: serde_json::json!({"working_directory": path}),
        }]
    }

    #[test]
    fn filesystem_owner_prepares_path_operations_without_generic_extractors() {
        let workspace = std::env::temp_dir();
        let path = workspace.join("src/lib.rs");
        let operation = |definition: ToolDefinition, arguments| {
            let request = bcode_tool::ToolPreparationRequest {
                invocation: bcode_tool::ToolInvocationDescriptor {
                    invocation_id: "call".to_owned(),
                    tool_name: definition.name.clone(),
                    arguments,
                },
                host_context: workspace_context(&workspace),
            };
            filesystem_policy_operation(&request, &definition).expect("filesystem policy")
        };
        let read = operation(read_tool_definition(), json!({"path": "src/lib.rs"}));
        assert!(!read.requires_permission);
        assert_eq!(read.identity.aliases, vec!["read"]);
        assert_eq!(read.identity.capabilities, vec!["filesystem.read"]);
        assert_eq!(read.identity.permission_category.as_deref(), Some("read"));
        assert_eq!(
            read.operation,
            bcode_plugin_sdk::ToolPolicyOperation::Read {
                paths: vec![path.display().to_string()],
            }
        );
        let write = operation(write_tool_definition(), json!({"path": "src/lib.rs"}));
        assert!(write.requires_permission);
        assert_eq!(write.identity.aliases, vec!["write"]);
        assert_eq!(write.identity.capabilities, vec!["filesystem.write"]);
        assert_eq!(write.identity.permission_category.as_deref(), Some("write"));
        assert_eq!(
            write.operation,
            bcode_plugin_sdk::ToolPolicyOperation::Write {
                paths: vec![path.display().to_string()],
                category: "write".to_owned(),
            }
        );
        assert_eq!(
            serde_json::from_value::<FilesystemPreparationDescriptor>(write.descriptor)
                .expect("Filesystem descriptor"),
            FilesystemPreparationDescriptor {
                workspace_root: Some(workspace),
                path: Some(path),
            }
        );
    }

    #[test]
    fn filesystem_relative_path_requires_workspace_context() {
        let definition = read_tool_definition();
        let request = bcode_tool::ToolPreparationRequest {
            invocation: bcode_tool::ToolInvocationDescriptor {
                invocation_id: "call".to_owned(),
                tool_name: definition.name.clone(),
                arguments: json!({"path": "src/lib.rs"}),
            },
            host_context: Vec::new(),
        };

        let error = filesystem_policy_operation(&request, &definition)
            .expect_err("relative path without workspace");

        assert!(error.contains("requires workspace host context"));
    }

    #[test]
    fn filesystem_invocation_replaces_path_with_owner_prepared_path() {
        let mut arguments = json!({"path": "src/lib.rs", "offset": 2});
        let descriptor = FilesystemPreparationDescriptor {
            workspace_root: Some(PathBuf::from("/tmp/workspace")),
            path: Some(PathBuf::from("/tmp/workspace/src/lib.rs")),
        };

        apply_filesystem_preparation(&mut arguments, &descriptor)
            .expect("apply Filesystem preparation");

        assert_eq!(arguments["path"], "/tmp/workspace/src/lib.rs");
        assert_eq!(arguments["offset"], 2);
    }

    #[test]
    fn filesystem_invocation_rejects_missing_path_descriptor() {
        let mut arguments = json!({"path": "src/lib.rs"});

        let error = apply_filesystem_preparation(
            &mut arguments,
            &FilesystemPreparationDescriptor::default(),
        )
        .expect_err("missing prepared path");

        assert!(error.contains("missing path"));
    }

    #[test]
    fn progress_uses_neutral_invocation_lifecycle_contract() {
        let event = progress_lifecycle_event("filesystem-call", 4, "searching".to_owned());
        let encoded = serde_json::to_vec(&event).expect("lifecycle should encode");
        let decoded: ToolInvocationLifecycleEvent =
            serde_json::from_slice(&encoded).expect("lifecycle should decode");
        assert_eq!(decoded.invocation_id, "filesystem-call");
        assert_eq!(decoded.sequence, 4);
        assert_eq!(decoded.stage, ToolInvocationLifecycleStage::Progress);
        assert_eq!(decoded.message.as_deref(), Some("searching"));
    }

    pub fn temp_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "bcode-filesystem-plugin-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        path
    }

    #[test]
    fn compact_batch_output_preserves_outcomes_without_copying_diff_text() {
        let outcome = json!({"version":1,"is_error":true,"files":[
            {"path":"first","status":"committed","error":null,"change":{"omitted":false,"old_text":"old".repeat(4096),"new_text":"new".repeat(4096)}},
            {"path":"second","status":"unknown","error":"inspect before retrying","change":null},
            {"path":"third","status":"committed","error":null,"change":{"omitted":true,"reason":"display_budget"}}
        ]});
        let output = compact_batch_output(&outcome);
        assert!(output.len() < 1024);
        let decoded: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(decoded["files"][0]["change"]["available"], true);
        assert!(decoded["files"][0]["change"].get("old_text").is_none());
        assert_eq!(decoded["files"][1]["status"], "unknown");
        assert_eq!(decoded["files"][1]["error"], "inspect before retrying");
        assert_eq!(decoded["files"][2]["change"]["available"], false);
        assert_eq!(decoded["files"][2]["change"]["reason"], "display_budget");
        assert_eq!(
            outcome["files"][0]["change"]["old_text"],
            "old".repeat(4096)
        );
    }

    #[test]
    fn batch_artifact_preserves_ordered_partial_and_unknown_outcomes() {
        let outcome = json!({"version":1,"is_error":true,"files":[
            {"path":"first","status":"committed","error":null},
            {"path":"second","status":"unknown","error":"inspect before retrying"},
            {"path":"third","status":"not_attempted","error":null}
        ]});
        let result = batch_outcome_artifact("batch-call", outcome.clone());
        let encoded = serde_json::to_value(&result).unwrap();
        let decoded: ToolInvocationResult = serde_json::from_value(encoded).unwrap();
        let ToolInvocationResult::Artifact { artifact } = decoded else {
            panic!("expected batch artifact");
        };
        assert_eq!(artifact.schema, "bcode.filesystem.batch");
        assert_eq!(artifact.schema_version, 1);
        assert_eq!(artifact.producer_plugin_id, "bcode.filesystem");
        assert_eq!(artifact.tool_call_id.as_deref(), Some("batch-call"));
        assert_eq!(artifact.metadata, outcome);
    }

    #[test]
    fn write_and_edit_responses_include_file_change_result() {
        let root = temp_dir("presentation");
        let write_response = tool_write(
            serde_json::json!({
                "path": root.join("file.txt"),
                "contents": "hello",
            }),
            None,
            "test",
        );
        assert_file_change_artifact(write_response.result, "filesystem.write", "wrote 5 bytes");

        let edit_response = tool_edit(
            serde_json::json!({
                "path": root.join("file.txt"),
                "old_text": "hello",
                "new_text": "hello world",
            }),
            None,
            "test",
            batch_request::SnapshotLimits::default().max_file_bytes,
            &|| false,
        );
        assert_file_change_artifact(
            edit_response.result,
            "filesystem.edit",
            "applied 1 replacement",
        );
        let _ = std::fs::remove_dir_all(root);
    }

    fn assert_file_change_artifact(
        result: Option<ToolInvocationResult>,
        tool_name: &str,
        summary: &str,
    ) {
        let Some(ToolInvocationResult::Artifact { artifact }) = result else {
            panic!("expected artifact result");
        };
        assert_eq!(artifact.schema, "bcode.filesystem.change");
        assert_eq!(artifact.producer_plugin_id, "bcode.filesystem");
        assert_eq!(artifact.metadata["tool_name"], tool_name);
        assert_eq!(artifact.metadata["summary"], summary);
        assert!(artifact.metadata["path"].is_string());
    }

    #[test]
    fn read_text_supports_offset_and_limit() {
        let root = temp_dir("read-offset-limit");
        let file = root.join("file.txt");
        std::fs::write(&file, "one\ntwo\nthree\nfour\n").expect("write file");

        let response = settled(read_path_for_tool(
            &file,
            &ReadRequest {
                path: file.clone(),
                offset: Some(2),
                line_offset_bytes: None,
                limit: Some(2),
            },
            &root,
            "test-read",
            &InvocationHostPort::default(),
        ));

        assert!(!response.is_error);
        assert!(response.output.starts_with("two\nthree"));
        assert!(response.output.contains("Use offset=4 to continue"));
        let Some(ToolInvocationResult::Artifact { artifact }) = response.result else {
            panic!("expected a file artifact");
        };
        assert_eq!(artifact.metadata[TOOL_ARTIFACT_OUTPUT_LINES_KEY], 2);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn artifact_read_can_return_tail_without_full_read() {
        let root = temp_dir("artifact-read-tail");
        let file = root.join("artifact.txt");
        std::fs::write(&file, "head-middle-tail").expect("write artifact");

        let response = read_artifact(
            &file,
            &ArtifactReadRequest {
                path: file.clone(),
                offset_bytes: None,
                max_bytes: Some(4),
                from_end: true,
            },
        )
        .expect("read artifact tail");

        assert_eq!(response.contents, "tail");
        assert_eq!(response.total_bytes, 16);
        assert!(response.truncated);
        let _ = std::fs::remove_dir_all(root);
    }

    /// Reading any bytes in steps of any size returns all of them, in order.
    #[test]
    fn artifact_slices_advance_over_any_bytes() {
        let samples: [&[u8]; 7] = [
            b"",
            b"plain",
            "é界🙂e\u{301}".as_bytes(),
            b"log \xff bad \xc3\xa9 end",
            b"\x80\x80\x80\x80\x80",
            b"\xf0\x9f\x99",
            b"a\xe2\x82\xffb\xf0\x9f\x99\x82\xc3",
        ];
        for bytes in samples {
            for max_bytes in 0..=bytes.len() + 1 {
                for offset in 0..=bytes.len() + 1 {
                    for from_end in [false, true] {
                        let (start, end) = artifact_slice(bytes, offset, max_bytes, from_end);
                        assert!(start <= end && end <= bytes.len());
                        assert!(split_character(bytes, start).is_none());
                        assert!(split_character(bytes, end).is_none());
                    }
                }
                if max_bytes == 0 {
                    continue;
                }
                let mut offset = 0;
                while offset < bytes.len() {
                    let (start, end) = artifact_slice(bytes, offset, max_bytes, false);
                    assert_eq!(start, offset);
                    assert!(end > start);
                    offset = end;
                }
                let tail = bytes.len().saturating_sub(max_bytes);
                let (start, end) = artifact_slice(bytes, tail, max_bytes, true);
                assert_eq!(end, bytes.len());
                assert!(start < end || bytes.is_empty());
            }
        }
    }

    #[test]
    fn artifact_tools_read_around_an_invalid_byte() {
        let root = temp_dir("artifact-invalid");
        let file = root.join("build.log");
        std::fs::write(&file, b"ok\nbad \xff byte\nerror: \xc3\xa9\n").expect("write artifact");
        let read = |offset_bytes, max_bytes| {
            read_artifact(
                &file,
                &ArtifactReadRequest {
                    path: file.clone(),
                    offset_bytes: Some(offset_bytes),
                    max_bytes: Some(max_bytes),
                    from_end: false,
                },
            )
            .expect("read artifact")
        };
        let all = read(0, 100);
        assert_eq!(all.contents, "ok\nbad \u{fffd} byte\nerror: é\n");
        assert_eq!(all.returned_bytes, 24);
        assert!(!all.truncated);
        let after = read(14, 9);
        assert_eq!(after.contents, "error: é");
        assert_eq!((after.offset_bytes, after.returned_bytes), (14, 9));

        let found = settled(grep_artifact(
            &file,
            &ArtifactGrepRequest {
                path: file.clone(),
                pattern: Some("error".to_string()),
                ..ArtifactGrepRequest::default()
            },
            &bcode_plugin_sdk::ServiceCancellation::default(),
        ))
        .expect("grep artifact");
        assert_eq!(found.matches[0].line_number, 3);
        assert_eq!(found.total_bytes, 24);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn reads_advance_through_a_long_line() {
        let root = temp_dir("read-long-line");
        let file = root.join("bundle.js");
        // The odd first byte puts the read limit inside a character.
        let long = format!("x{}", "é".repeat(DEFAULT_READ_MAX_BYTES));
        std::fs::write(&file, format!("first\n{long}\nlast\n")).expect("write file");
        let read = |offset: usize, line_offset: u64| {
            let response = settled(read_path_for_tool(
                &file,
                &ReadRequest {
                    path: file.clone(),
                    offset: Some(offset),
                    line_offset_bytes: usize::try_from(line_offset).ok(),
                    limit: None,
                },
                &root,
                "test-read",
                &InvocationHostPort::default(),
            ));
            assert!(!response.is_error);
            let Some(ToolInvocationResult::Artifact { artifact }) = response.result else {
                panic!("expected artifact result");
            };
            (response.output, artifact.metadata)
        };
        let (output, _) = read(1, 0);
        assert!(output.starts_with("first\n\n[Showing lines 1-1 of 3. Use offset=2 to"));

        let mut line_offset = 0;
        let mut text = String::new();
        loop {
            let (output, metadata) = read(2, line_offset);
            text.push_str(output.split("\n\n[").next().expect("text"));
            let Some(next) = metadata["next_line_offset_bytes"].as_u64() else {
                break;
            };
            assert!(next > line_offset);
            assert!(output.contains(&format!("Use offset=2 and line_offset_bytes={next} to")));
            line_offset = next;
        }
        assert!(text == format!("{long}\nlast"), "the reads lost text");
        let _ = std::fs::remove_dir_all(root);
    }

    fn list(path: &Path, recursive: bool, max_entries: Option<usize>) -> ListResponse {
        list_readable(path, recursive, max_entries, |paths| {
            Ok(vec![true; paths.len()])
        })
    }

    fn list_readable(
        path: &Path,
        recursive: bool,
        max_entries: Option<usize>,
        readable: impl Fn(&[PathBuf]) -> std::io::Result<Vec<bool>> + Sync,
    ) -> ListResponse {
        settled(list_directory(
            &ListRequest {
                path: path.to_path_buf(),
                recursive,
                max_entries,
                timeout_ms: None,
            },
            &Answers(readable),
            bcode_plugin_sdk::ServiceCancellation::default(),
            None,
        ))
        .expect("list")
    }

    #[test]
    fn list_reports_only_a_limit_that_left_something_out() {
        let root = temp_dir("list-limit");
        std::fs::create_dir(root.join("a")).expect("directory");
        std::fs::write(root.join("a/b"), "").expect("file");
        let exact = list(&root, true, Some(2));
        assert!(!exact.partial);
        assert_eq!(exact.message, None);
        let limited = list(&root, true, Some(1));
        assert_eq!(limited.entries.len(), 1);
        assert!(limited.partial);
        assert!(limited.message.expect("message").contains("limit 1"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn list_leaves_out_and_counts_what_the_call_may_not_read() {
        let root = temp_dir("list-denied");
        for path in ["a", "secret/deep/c", "secret/public", "src/b"] {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
            std::fs::write(path, "").expect("file");
        }
        let readable = |paths: &[PathBuf]| {
            Ok(paths
                .iter()
                .map(|path| path.ends_with("public") || !path.iter().any(|name| name == "secret"))
                .collect())
        };
        let names = |response: &ListResponse| {
            response
                .entries
                .iter()
                .map(|entry| {
                    let path = Path::new(&entry.path).strip_prefix(&root).expect("below");
                    path.to_string_lossy().replace('\\', "/")
                })
                .collect::<Vec<_>>()
        };
        let all = list_readable(&root, true, None, readable);
        assert_eq!(names(&all), ["a", "secret/public", "src", "src/b"]);
        assert_eq!(all.skipped, BTreeMap::from([("denied", 3)]));
        assert!(all.partial);
        let message = all.message.expect("message");
        assert!(message.contains("left out: 3"), "{message}");
        assert!(!message.contains("deep"), "{message}");

        // What is left out takes no place of the limit.
        let flat = list_readable(&root, false, Some(2), readable);
        assert_eq!(names(&flat), ["a", "src"]);
        assert_eq!(flat.skipped, BTreeMap::from([("denied", 1)]));
        assert!(!flat.message.expect("message").contains("limit"));

        let everything = list(&root, true, None);
        assert_eq!(everything.entries.len(), 7);
        assert!(!everything.partial);
        let result = serde_json::to_value(&everything).expect("JSON");
        assert_eq!(result.get("skipped"), None);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn list_and_find_show_nothing_when_the_host_does_not_answer() {
        let root = temp_dir("list-unanswered");
        std::fs::write(root.join("a"), "").expect("file");
        let unanswered = Answers(|_: &[PathBuf]| Err(std::io::Error::other("no answer")));
        let cancellation = bcode_plugin_sdk::ServiceCancellation::default();
        let list = ListRequest {
            path: root.clone(),
            recursive: false,
            max_entries: None,
            timeout_ms: None,
        };
        let error = settled(list_directory(
            &list,
            &unanswered,
            cancellation.clone(),
            None,
        ))
        .unwrap_err();
        assert_eq!(error.to_string(), "no answer");
        let find = FindRequest {
            path: root.clone(),
            pattern: "a".to_owned(),
            include_ignored: false,
            max_results: None,
            timeout_ms: None,
        };
        let error = settled(path_find::find_paths(
            &find,
            &unanswered,
            &cancellation,
            None,
        ))
        .unwrap_err();
        assert_eq!(error.to_string(), "no answer");
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn list_keeps_working_around_broken_entries() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let root = temp_dir("list-broken");
        let closed = root.join("closed");
        std::fs::create_dir(&closed).expect("directory");
        std::fs::write(root.join("file"), "").expect("file");
        symlink("missing", root.join("dangling")).expect("link");
        symlink("loop", root.join("loop")).expect("link");
        symlink(".", root.join("self")).expect("link");
        let set_mode = |mode| {
            std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(mode))
                .expect("set mode");
        };
        set_mode(0o000);
        let flat = list(&root, false, None);
        let recursive = list(&root, true, None);
        set_mode(0o755);
        for response in [&flat, &recursive] {
            let kinds = response
                .entries
                .iter()
                .map(|entry| entry.kind.as_str())
                .collect::<Vec<_>>();
            assert_eq!(
                kinds,
                ["directory", "broken", "file", "broken", "directory"]
            );
            assert!(response.entries[1].error.is_some());
        }
        assert!(!flat.partial);
        assert!(recursive.partial);
        assert!(recursive.entries[0].error.is_some());
        let message = recursive.message.expect("message");
        assert!(message.contains("could not be read completely: 1"));
        assert!(message.contains("not entered: 1"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn artifact_grep_searches_literal_matches() {
        let root = temp_dir("artifact-grep");
        let file = root.join("artifact.txt");
        std::fs::write(&file, "alpha\nbeta\nALPHA\n").expect("write artifact");

        let response = settled(grep_artifact(
            &file,
            &ArtifactGrepRequest {
                path: file.clone(),
                pattern: Some("alpha".to_string()),
                ignore_case: true,
                max_matches: Some(10),
                ..ArtifactGrepRequest::default()
            },
            &bcode_plugin_sdk::ServiceCancellation::default(),
        ))
        .expect("grep artifact");

        assert_eq!(response.matches.len(), 2);
        assert_eq!(response.matches[0].line_number, 1);
        assert_eq!(response.matches[1].line_number, 3);
        assert!(!response.partial);
        assert_eq!(response.next, None);

        // Exact max_matches is not partial.
        let exact = settled(grep_artifact(
            &file,
            &ArtifactGrepRequest {
                path: file.clone(),
                pattern: Some("alpha".to_string()),
                ignore_case: true,
                max_matches: Some(2),
                ..ArtifactGrepRequest::default()
            },
            &bcode_plugin_sdk::ServiceCancellation::default(),
        ))
        .expect("exact grep artifact");
        assert_eq!(exact.matches.len(), 2);
        assert!(!exact.partial);
        assert_eq!(exact.next, None);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn artifact_grep_supports_regex_multi_patterns_context_bounds_pagination_and_cancel() {
        let root = temp_dir("artifact-grep-extended");
        let file = root.join("artifact.log");
        let long_line = format!("{}ERROR: failure{}", "x".repeat(1200), "y".repeat(1200));
        std::fs::write(
            &file,
            format!("setup\nWARN: slow\nmiddle\n{long_line}\nafter\n"),
        )
        .expect("write artifact");

        // Multi-pattern regex with context and bounded excerpt.
        let response = settled(grep_artifact(
            &file,
            &ArtifactGrepRequest {
                path: file.clone(),
                patterns: vec!["^WARN:".to_owned(), "ERROR: \\w+".to_owned()],
                regex: true,
                context: Some(1),
                max_line_bytes: Some(80),
                ..ArtifactGrepRequest::default()
            },
            &bcode_plugin_sdk::ServiceCancellation::default(),
        ))
        .expect("extended grep artifact");
        assert!(!response.partial);
        assert_eq!(response.matches.len(), 2);
        assert_eq!(response.matches[0].line_number, 2);
        assert_eq!(response.matches[0].before, vec!["setup"]);
        assert_eq!(response.matches[0].after, vec!["middle"]);
        assert_eq!(response.matches[1].line_number, 4);
        assert!(response.matches[1].excerpt.is_some());
        assert!(response.matches[1].line.contains("ERROR: failure"));
        assert!(response.matches[1].line.len() <= 80);
        assert_eq!(response.matches[1].after, vec!["after"]);

        // Pagination via next/cursor when max_matches is exceeded.
        let page1 = settled(grep_artifact(
            &file,
            &ArtifactGrepRequest {
                path: file.clone(),
                patterns: vec!["WARN:".to_owned(), "ERROR:".to_owned()],
                max_matches: Some(1),
                ..ArtifactGrepRequest::default()
            },
            &bcode_plugin_sdk::ServiceCancellation::default(),
        ))
        .expect("page 1");
        assert!(page1.partial);
        assert_eq!(page1.matches.len(), 1);
        assert_eq!(page1.matches[0].line_number, 2);
        let cursor = page1.next.expect("cursor");

        let page2 = settled(grep_artifact(
            &file,
            &ArtifactGrepRequest {
                path: file.clone(),
                patterns: vec!["WARN:".to_owned(), "ERROR:".to_owned()],
                max_matches: Some(1),
                cursor: Some(cursor),
                ..ArtifactGrepRequest::default()
            },
            &bcode_plugin_sdk::ServiceCancellation::default(),
        ))
        .expect("page 2");
        assert!(!page2.partial);
        assert_eq!(page2.matches.len(), 1);
        assert_eq!(page2.matches[0].line_number, 4);
        assert_eq!(page2.next, None);

        // Cancellation stops artifact grep.
        let cancelled = bcode_plugin_sdk::ServiceCancellation::default();
        cancelled.cancel();
        let stopped = settled(grep_artifact(
            &file,
            &ArtifactGrepRequest {
                path: file.clone(),
                pattern: Some("WARN".to_owned()),
                ..ArtifactGrepRequest::default()
            },
            &cancelled,
        ))
        .expect("cancelled artifact grep");
        assert!(stopped.partial);
        assert_eq!(stopped.matches, Vec::<GrepMatch>::new());

        // Directory path is rejected.
        let err = settled(grep_artifact(
            &root,
            &ArtifactGrepRequest {
                path: root.clone(),
                pattern: Some("WARN".to_owned()),
                ..ArtifactGrepRequest::default()
            },
            &bcode_plugin_sdk::ServiceCancellation::default(),
        ))
        .unwrap_err();
        assert!(err.contains("not a file"), "{err}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn artifact_grep_rejects_malformed_and_mixed_crlf_regex_patterns() {
        let root = temp_dir("artifact-grep-invalid-regex");
        let file = root.join("artifact.log");
        std::fs::write(&file, "|\nWARN\r\nERROR\r\n").expect("write artifact");

        // Malformed regexes are validated independently before combining patterns.
        let bad_regex = settled(grep_artifact(
            &file,
            &ArtifactGrepRequest {
                path: file.clone(),
                patterns: vec!["[a".to_owned(), "b]".to_owned()],
                regex: true,
                ..ArtifactGrepRequest::default()
            },
            &bcode_plugin_sdk::ServiceCancellation::default(),
        ))
        .unwrap_err();
        assert!(bad_regex.contains("\"[a\""), "{bad_regex}");

        // Mixed explicit-\r and implicit-CRLF regex patterns are rejected explicitly.
        let mixed_crlf = settled(grep_artifact(
            &file,
            &ArtifactGrepRequest {
                path: file.clone(),
                patterns: vec![r"WARN\z".to_owned(), r"ERROR\r$".to_owned()],
                regex: true,
                ..ArtifactGrepRequest::default()
            },
            &bcode_plugin_sdk::ServiceCancellation::default(),
        ))
        .unwrap_err();
        assert!(
            mixed_crlf.contains("cannot mix regex patterns"),
            "{mixed_crlf}"
        );

        // Cancelled or expired artifact grep interrupts before compiling a malformed regex tail.
        let mut patterns: Vec<String> = (0..16).map(|index| format!(r"tag{index}:\w{{10}}")).collect();
        patterns.push("(".to_owned());
        let cancelled = bcode_plugin_sdk::ServiceCancellation::default();
        cancelled.cancel();
        let stopped_cancel = settled(grep_artifact(
            &file,
            &ArtifactGrepRequest {
                path: file.clone(),
                patterns: patterns.clone(),
                regex: true,
                ..ArtifactGrepRequest::default()
            },
            &cancelled,
        ))
        .expect("cancelled artifact grep");
        assert!(stopped_cancel.partial);
        assert_eq!(stopped_cancel.matches, Vec::<GrepMatch>::new());

        let stopped_timeout = settled(grep_artifact(
            &file,
            &ArtifactGrepRequest {
                path: file.clone(),
                patterns,
                regex: true,
                timeout_ms: Some(0),
                ..ArtifactGrepRequest::default()
            },
            &bcode_plugin_sdk::ServiceCancellation::default(),
        ))
        .expect("timed-out artifact grep");
        assert!(stopped_timeout.partial);
        assert_eq!(stopped_timeout.matches, Vec::<GrepMatch>::new());

        // Artifact previews strip only one LF/CRLF terminator and preserve payload CR bytes.
        let cr_file = root.join("progress.log");
        std::fs::write(&cr_file, "ctx\r\r\nprogress\r\r\nprogress\r").expect("write cr artifact");
        let cr_found = settled(grep_artifact(
            &cr_file,
            &ArtifactGrepRequest {
                path: cr_file.clone(),
                pattern: Some("progress\r".to_owned()),
                before_context: Some(1),
                ..ArtifactGrepRequest::default()
            },
            &bcode_plugin_sdk::ServiceCancellation::default(),
        ))
        .expect("grep cr artifact");
        assert!(!cr_found.partial);
        assert_eq!(cr_found.matches.len(), 2);
        assert_eq!(cr_found.matches[0].line_number, 2);
        assert_eq!(cr_found.matches[0].line, "progress\r");
        assert_eq!(cr_found.matches[0].before, vec!["ctx\r"]);
        assert_eq!(cr_found.matches[1].line_number, 3);
        assert_eq!(cr_found.matches[1].line, "progress\r");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn artifact_grep_preserves_utf8_bom_matching_artifact_read() {
        let root = temp_dir("artifact-grep-bom");
        let bom_file = root.join("bom.log");
        std::fs::write(&bom_file, "\u{feff}needle\n").expect("write bom artifact");
        let bom_exact = settled(grep_artifact(
            &bom_file,
            &ArtifactGrepRequest {
                path: bom_file.clone(),
                pattern: Some("\u{feff}needle".to_owned()),
                ..ArtifactGrepRequest::default()
            },
            &bcode_plugin_sdk::ServiceCancellation::default(),
        ))
        .expect("grep bom exact artifact");
        assert!(!bom_exact.partial);
        assert_eq!(bom_exact.matches.len(), 1);
        assert_eq!(bom_exact.matches[0].line_number, 1);
        assert_eq!(bom_exact.matches[0].line, "\u{feff}needle");

        let bom_needle = settled(grep_artifact(
            &bom_file,
            &ArtifactGrepRequest {
                path: bom_file.clone(),
                pattern: Some("needle".to_owned()),
                ..ArtifactGrepRequest::default()
            },
            &bcode_plugin_sdk::ServiceCancellation::default(),
        ))
        .expect("grep bom needle artifact");
        assert!(!bom_needle.partial);
        assert_eq!(bom_needle.matches.len(), 1);
        assert_eq!(bom_needle.matches[0].line_number, 1);
        assert_eq!(bom_needle.matches[0].line, "\u{feff}needle");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn artifact_grep_extended_comment_does_not_suppress_crlf() {
        let root = temp_dir("artifact-grep-comment-cr");
        let file = root.join("crlf.log");
        std::fs::write(&file, "needle\r\nother\r\n").expect("write crlf artifact");

        let single = settled(grep_artifact(
            &file,
            &ArtifactGrepRequest {
                path: file.clone(),
                pattern: Some("(?x)needle$ # optional \\r\n".to_owned()),
                regex: true,
                ..ArtifactGrepRequest::default()
            },
            &bcode_plugin_sdk::ServiceCancellation::default(),
        ))
        .expect("single extended comment artifact grep");
        assert!(!single.partial);
        assert_eq!(single.matches.len(), 1);
        assert_eq!(single.matches[0].line_number, 1);

        let mixed = settled(grep_artifact(
            &file,
            &ArtifactGrepRequest {
                path: file.clone(),
                patterns: vec![
                    "(?x)needle$ # optional \\r\n".to_owned(),
                    r"other\r$".to_owned(),
                ],
                regex: true,
                ..ArtifactGrepRequest::default()
            },
            &bcode_plugin_sdk::ServiceCancellation::default(),
        ))
        .unwrap_err();
        assert!(mixed.contains("cannot mix regex patterns"), "{mixed}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn artifact_grep_smart_case_uses_parsed_regex_ast() {
        let root = temp_dir("artifact-grep-smart-case-ast");
        let file = root.join("mixed.log");
        std::fs::write(&file, "NEEDLE\r\nOTHER\r\nOther\r\n").expect("write mixed artifact");

        let comment_only = settled(grep_artifact(
            &file,
            &ArtifactGrepRequest {
                path: file.clone(),
                patterns: vec!["(?x)needle$ # TODO\n".to_owned(), "other$".to_owned()],
                regex: true,
                smart_case: true,
                ..ArtifactGrepRequest::default()
            },
            &bcode_plugin_sdk::ServiceCancellation::default(),
        ))
        .expect("smart-case comment artifact grep");
        assert!(!comment_only.partial);
        assert_eq!(
            comment_only
                .matches
                .iter()
                .map(|m| m.line_number)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );

        let real_upper = settled(grep_artifact(
            &file,
            &ArtifactGrepRequest {
                path: file.clone(),
                patterns: vec!["(?x)needle$ # TODO\n".to_owned(), "Other$".to_owned()],
                regex: true,
                smart_case: true,
                ..ArtifactGrepRequest::default()
            },
            &bcode_plugin_sdk::ServiceCancellation::default(),
        ))
        .expect("smart-case uppercase artifact grep");
        assert!(!real_upper.partial);
        assert_eq!(
            real_upper
                .matches
                .iter()
                .map(|m| m.line_number)
                .collect::<Vec<_>>(),
            vec![3]
        );

        let explicit_ignore = settled(grep_artifact(
            &file,
            &ArtifactGrepRequest {
                path: file.clone(),
                patterns: vec!["(?x)needle$ # TODO\n".to_owned(), "Other$".to_owned()],
                regex: true,
                smart_case: true,
                ignore_case: true,
                ..ArtifactGrepRequest::default()
            },
            &bcode_plugin_sdk::ServiceCancellation::default(),
        ))
        .expect("explicit ignore_case artifact grep");
        assert!(!explicit_ignore.partial);
        assert_eq!(
            explicit_ignore
                .matches
                .iter()
                .map(|m| m.line_number)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn artifact_grep_searches_nul_output_and_marks_oversized_lines_partial() {
        let root = temp_dir("artifact-grep-nul-and-huge");
        // Saved tool output containing NUL bytes remains searchable instead of being silently dropped.
        let nul_file = root.join("mixed-output.log");
        std::fs::write(&nul_file, b"needle\n\0tail\nsecond needle\n").expect("write nul artifact");
        let nul_found = settled(grep_artifact(
            &nul_file,
            &ArtifactGrepRequest {
                path: nul_file.clone(),
                pattern: Some("needle".to_owned()),
                ..ArtifactGrepRequest::default()
            },
            &bcode_plugin_sdk::ServiceCancellation::default(),
        ))
        .expect("grep nul artifact");
        assert!(!nul_found.partial);
        assert_eq!(nul_found.matches.len(), 2);
        assert_eq!(nul_found.matches[0].line_number, 1);
        assert_eq!(nul_found.matches[1].line_number, 3);

        // An artifact with a line beyond the searchable memory cap reports partial: true.
        let huge_file = root.join("huge-line.log");
        let mut huge = vec![b'x'; 16 * 1024 * 1024 + 1];
        huge.extend_from_slice(b"needle\n");
        std::fs::write(&huge_file, huge).expect("write huge artifact");
        let huge_found = settled(grep_artifact(
            &huge_file,
            &ArtifactGrepRequest {
                path: huge_file.clone(),
                pattern: Some("needle".to_owned()),
                ..ArtifactGrepRequest::default()
            },
            &bcode_plugin_sdk::ServiceCancellation::default(),
        ))
        .expect("grep huge artifact");
        assert!(huge_found.partial);
        assert_eq!(huge_found.matches, Vec::<GrepMatch>::new());
        assert!(
            huge_found
                .message
                .as_deref()
                .is_some_and(|message| message.contains("too large")),
            "{:?}",
            huge_found.message
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn read_image_returns_structured_image_content() {
        let root = temp_dir("read-image");
        let file = root.join("image.png");
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 1, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("write header");
            writer
                .write_image_data(&[255, 0, 0, 255])
                .expect("write image");
        }
        std::fs::write(&file, bytes).expect("write image file");

        let response = settled(read_path_for_tool(
            &file,
            &ReadRequest {
                path: file.clone(),
                offset: None,
                line_offset_bytes: None,
                limit: None,
            },
            &root,
            "test-image",
            &InvocationHostPort::default(),
        ));

        assert!(!response.is_error);
        assert!(response.output.contains("Read image file [image/png]"));
        assert_eq!(response.content.len(), 1);
        let ToolResultContent::ImageRef { image } = &response.content[0] else {
            panic!("expected image reference content");
        };
        assert_eq!(image.mime_type, "image/png");
        assert_eq!(image.path, file.display().to_string());
        assert_eq!(image.metadata.width, Some(1));
        assert_eq!(image.metadata.height, Some(1));
        let _ = std::fs::remove_dir_all(root);
    }

    /// A command that exits as its timeout fires leaves a process group holding only
    /// processes nobody has reaped yet. Terminating it reports the command's status.
    #[test]
    #[cfg(unix)]
    fn timeout_termination_of_an_exited_unreaped_group_reports_its_status() {
        let mut command = Command::new("sh");
        configure_command_for_timeout(&mut command);
        command.arg("-c").arg("exit 7").stdout(Stdio::piped());
        let mut child = command.spawn().expect("spawn");
        let mut stdout = child.stdout.take().expect("stdout");
        // End of output: the shell is exiting.
        std::io::Read::read_to_end(&mut stdout, &mut Vec::new()).expect("read");
        let group = i32::try_from(child.id()).expect("pid");
        // Until the shell is a zombie, signal 0 still reaches it. Darwin then refuses
        // to signal the group at all (EPERM); elsewhere the zombie still accepts it.
        // SAFETY: signal 0 only probes the group this test created; nothing is delivered.
        while cfg!(target_os = "macos") && unsafe { kill(-group, 0) } == 0 {
            std::thread::yield_now();
        }
        let status = terminate_child_after_timeout(&mut child).expect("terminated");
        assert_eq!(status.code(), Some(7));
    }

    #[test]
    #[cfg(unix)]
    fn external_command_timeout_kills_process_group() {
        let mut command = Command::new("sh");
        configure_command_for_timeout(&mut command);
        command
            .arg("-c")
            .arg("sh -c 'trap \"\" HUP TERM; sleep 5' | cat");
        let started = Instant::now();

        let output = run_external_command_with(
            command,
            Some(100),
            &bcode_plugin_sdk::ServiceCancellation::default(),
            |mut stdout| std::io::copy(&mut stdout, &mut std::io::sink()),
            |mut stderr| std::io::copy(&mut stderr, &mut std::io::sink()),
        )
        .expect("external output");

        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(output.timed_out);
    }
}
