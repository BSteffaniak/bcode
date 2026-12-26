//! PDF document plugin: the `document.extract` and `document.status` tools, direct text
//! extraction for other packages, and page rasterization in [`raster`].

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

mod download;
mod extract;
pub mod raster;

#[cfg(test)]
mod extraction_tests;

#[cfg(feature = "tui")]
mod document_tui;

use bcode_model_provider_runtime::RetainedRuntime;
use bcode_plugin_sdk::path::display;
use bcode_plugin_sdk::prelude::*;
use bcode_tool::{
    ToolArtifact, ToolDefinition, ToolInvocationLifecycleEvent, ToolInvocationLifecycleStage,
    ToolInvocationRequest, ToolInvocationResponse, ToolInvocationResult, ToolList,
};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use thiserror::Error;
use tokio::io::AsyncReadExt as _;

const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_MAX_BYTES: usize = 20 * 1024 * 1024;
const MAX_BYTES: usize = 100 * 1024 * 1024;
const MAX_DOWNLOAD_BYTES: u64 = 100 * 1024 * 1024;
const USER_AGENT: &str = concat!("Bcode/", env!("CARGO_PKG_VERSION"));
const DOCUMENT_PLUGIN_ID: &str = "bcode.document";
const DOCUMENT_REQUEST_SCHEMA: &str = "bcode.document.request";
const DOCUMENT_EXTRACT_SCHEMA: &str = "bcode.document.extract_result";
const DOCUMENT_STATUS_SCHEMA: &str = "bcode.document.status";

/// document extraction plugin.
#[derive(Default)]
pub struct DocumentPlugin {
    runtime: RetainedRuntime,
}

impl Plugin for DocumentPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn bcode_tool::contract::v2::Tool>();
    }

    async fn deactivate(&self, _cx: &mut author::Deactivation) -> author::Result<()> {
        self.runtime
            .release(Duration::from_secs(5))
            .await
            .map_err(|error| author::Error::failed(error.to_string()))
    }
}

/// The document tools. Extraction runs on the plugin's own provider runtime and is awaited,
/// never blocked on, from the host's executor.
impl bcode_tool::contract::v2::Tool for DocumentPlugin {
    fn list_tools(&self, _cx: &Call) -> impl Future<Output = author::Result<ToolList>> + Send {
        std::future::ready(Ok(list_tools()))
    }

    fn prepare_tool(
        &self,
        _cx: &Call,
        request: bcode_tool::ToolPreparationRequest,
    ) -> impl Future<Output = author::Result<bcode_tool::ToolPreparationResponse>> + Send {
        std::future::ready(
            prepare_tool(
                &request,
                [extract_tool_definition(), status_tool_definition()],
                document_policy_operation,
            )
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
        let context = tool_service::invocation_context(
            cx,
            DOCUMENT_PLUGIN_ID,
            ServiceEventEmitter::from_tool_events(events),
        )?;
        Ok(self.invoke_tool(&context, &request).await)
    }
}

#[derive(Clone)]
struct ProgressReporter {
    events: ServiceEventEmitter,
    tool_call_id: String,
    working_directory: PathBuf,
    sequence: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl ProgressReporter {
    fn new(events: ServiceEventEmitter, tool_call_id: String, working_directory: PathBuf) -> Self {
        Self {
            events,
            tool_call_id,
            working_directory,
            sequence: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    fn emit_path(&self, label: &str, path: &Path) {
        self.emit(format!(
            "{label}: {}",
            display(path, &self.working_directory)
        ));
    }

    fn emit(&self, message: impl Into<String>) {
        let sequence = self
            .sequence
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .saturating_add(1);
        let event = progress_lifecycle_event(&self.tool_call_id, sequence, message.into());
        if let Ok(payload) =
            bcode_tool::encode_tool_event(&bcode_tool::TypedToolEvent::Lifecycle(event))
        {
            self.events.emit(&payload);
        }
    }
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct DocumentPreparationDescriptor {
    #[serde(default)]
    workspace_root: Option<PathBuf>,
    #[serde(default)]
    source_path: Option<PathBuf>,
}

fn document_workspace_root(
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
        return Err("duplicate Document workspace host context".to_owned());
    }
    if entry.schema_version != bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION {
        return Err(format!(
            "unsupported Document workspace host context version {}; expected {}",
            entry.schema_version,
            bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION
        ));
    }
    let root = entry
        .payload
        .get("working_directory")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "Document workspace host context working_directory is missing".to_owned())?;
    let root = PathBuf::from(root);
    if !root.is_absolute() {
        return Err("Document workspace working directory must be absolute".to_owned());
    }
    Ok(Some(root))
}

fn document_policy_operation(
    request: &bcode_tool::ToolPreparationRequest,
    definition: &ToolDefinition,
) -> Result<bcode_plugin_sdk::ToolPolicyPreparation, String> {
    let workspace_root = document_workspace_root(request)?;
    let (operation, source_path) = match definition.name.as_str() {
        "document.status" => (bcode_plugin_sdk::ToolPolicyOperation::ReadOnly, None),
        "document.extract" => {
            let extract =
                serde_json::from_value::<ExtractRequest>(request.invocation.arguments.clone())
                    .map_err(|error| format!("invalid Document extraction request: {error}"))?;
            match source(&extract).map_err(|error| error.to_string())? {
                DocumentSource::Url(url) => (
                    bcode_plugin_sdk::ToolPolicyOperation::Web { url: Some(url) },
                    None,
                ),
                DocumentSource::Path(path) => {
                    let path = if path.is_absolute() {
                        path
                    } else {
                        workspace_root
                            .as_ref()
                            .ok_or_else(|| {
                                "Document relative path requires workspace host context".to_owned()
                            })?
                            .join(path)
                    };
                    (
                        bcode_plugin_sdk::ToolPolicyOperation::Read {
                            paths: vec![path.display().to_string()],
                        },
                        Some(path),
                    )
                }
            }
        }
        name => return Err(format!("unsupported document policy operation: {name}")),
    };
    let identity = match definition.name.as_str() {
        "document.extract" => bcode_plugin_sdk::ToolPolicyIdentity {
            aliases: vec!["read".to_string()],
            compatibility_aliases: Vec::new(),
            capabilities: Vec::new(),
            permission_category: Some("read".to_string()),
        },
        "document.status" => bcode_plugin_sdk::ToolPolicyIdentity::default(),
        name => return Err(format!("unsupported document policy operation: {name}")),
    };
    Ok(bcode_plugin_sdk::ToolPolicyPreparation::new(
        definition.name == "document.extract",
        operation,
    )
    .with_identity(identity)
    .with_descriptor(
        serde_json::to_value(DocumentPreparationDescriptor {
            workspace_root,
            source_path,
        })
        .map_err(|error| error.to_string())?,
    ))
}

fn apply_document_preparation(
    request: &mut ExtractRequest,
    descriptor: &DocumentPreparationDescriptor,
) -> Result<(), String> {
    match source(request).map_err(|error| error.to_string())? {
        DocumentSource::Path(_) => {
            let source_path = descriptor.source_path.clone().ok_or_else(|| {
                "Document preparation descriptor is missing the local source path".to_owned()
            })?;
            request.path = Some(source_path);
        }
        DocumentSource::Url(_) if descriptor.source_path.is_some() => {
            return Err(
                "Document preparation descriptor contains a source path for a URL request"
                    .to_owned(),
            );
        }
        DocumentSource::Url(_) => {}
    }
    Ok(())
}

impl DocumentPlugin {
    async fn invoke_tool(
        &self,
        context: &NativeServiceContext,
        invocation: &ToolInvocationRequest,
    ) -> ToolInvocationResponse {
        if context.cancellation.is_cancelled() {
            return tool_error("document tool cancelled".to_string());
        }
        let mut presentation = PrimaryPresentationPublisher::with_limits_and_cancellation(
            context.events.clone(),
            &invocation.tool_call_id,
            DOCUMENT_PLUGIN_ID,
            DOCUMENT_REQUEST_SCHEMA,
            1,
            bcode_tool::ToolPresentationRetention::RetainLatest,
            context.transient_progress_limits,
            context.cancellation.clone(),
        );
        let _ = presentation.replace(&request_visual_payload(
            &invocation.name,
            &invocation.arguments,
        ));
        match invocation.name.as_str() {
            "document.extract" => {
                self.invoke_extract(invocation, context.events.clone(), &context.cancellation)
                    .await
            }
            "document.status" => invoke_status(&invocation.tool_call_id),
            _ => ToolInvocationResponse {
                output: format!("unsupported document tool: {}", invocation.name),
                is_error: true,
                content: Vec::new(),
                full_output: None,
                result: None,
            },
        }
    }

    async fn invoke_extract(
        &self,
        invocation: &ToolInvocationRequest,
        events: ServiceEventEmitter,
        cancellation: &bcode_plugin_sdk::ServiceCancellation,
    ) -> ToolInvocationResponse {
        let mut request =
            match serde_json::from_value::<ExtractRequest>(invocation.arguments.clone()) {
                Ok(request) => request,
                Err(error) => return tool_error(error.to_string()),
            };
        let descriptor = match serde_json::from_value::<DocumentPreparationDescriptor>(
            invocation.preparation_descriptor.clone(),
        ) {
            Ok(descriptor) => descriptor,
            Err(error) => {
                return tool_error(format!("invalid Document preparation descriptor: {error}"));
            }
        };
        if let Err(error) = apply_document_preparation(&mut request, &descriptor) {
            return tool_error(error);
        }
        let runtime = match self.runtime.get() {
            Ok(runtime) => runtime,
            Err(error) => return tool_error(format!("document runtime unavailable: {error}")),
        };
        let progress = ProgressReporter::new(
            events,
            invocation.tool_call_id.clone(),
            descriptor
                .workspace_root
                .unwrap_or_else(|| PathBuf::from(".")),
        );
        progress.emit("document extraction started");
        let extraction = runtime.execute(extract_async(request, Some(progress)));
        let Some(outcome) = until_cancelled(cancellation, extraction).await else {
            return tool_error("document tool cancelled".to_owned());
        };
        match outcome {
            Ok(Ok(response)) => json_tool_response_with_artifact(
                &response,
                &invocation.tool_call_id,
                "extract",
                DOCUMENT_EXTRACT_SCHEMA,
                "Document extraction",
            ),
            Ok(Err(error)) => tool_error(error.to_string()),
            Err(error) => tool_error(error.to_string()),
        }
    }
}

/// Await `work`, or drop it and return `None` once the call is cancelled.
///
/// Dropping work of the provider runtime aborts it, which ends its child processes.
async fn until_cancelled<T>(
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
    work: impl Future<Output = T>,
) -> Option<T> {
    let waiter = cancellation.link_shared().waiter();
    let mut work = std::pin::pin!(work);
    std::future::poll_fn(|cx| {
        if waiter.poll_cancelled(cx).is_ready() {
            return std::task::Poll::Ready(None);
        }
        work.as_mut().poll(cx).map(Some)
    })
    .await
}

/// Input to PDF text extraction, built by deserializing its fields `url`, `path`, `max_bytes`,
/// `max_download_bytes` and `timeout_ms`, all optional.
///
/// Exactly one of `url` (`http://` or `https://`) and `path` must be nonempty. `max_bytes` limits
/// only the returned text; it defaults to 20 MiB and is clamped to between 1 byte and 100 MiB.
/// `max_download_bytes` limits only the downloaded file; it defaults to 100 MiB, which is also the
/// most it can be, and a larger file is refused rather than cut. `timeout_ms` applies to the
/// download and to each extractor separately, and defaults to 30 seconds.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ExtractRequest {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    path: Option<PathBuf>,
    #[serde(default)]
    max_bytes: Option<usize>,
    #[serde(default)]
    max_download_bytes: Option<u64>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExtractResponse {
    /// The requested URL (not the one reached after redirects) or the local path.
    pub source: String,
    /// Always `application/pdf`.
    pub content_type: String,
    /// Always `document_extraction`.
    pub artifact_kind: String,
    /// The extracted text, cut at a character boundary to at most `max_bytes` bytes.
    pub text: String,
    /// Whether the extracted text was longer than `max_bytes`, so that `text` is only its
    /// beginning. The file itself is never cut.
    pub truncated: bool,
    /// Length of `text` in bytes. Zero in results of versions that did not report it.
    #[serde(default)]
    pub text_bytes: usize,
    /// Length of the whole extracted text in bytes. Zero in results of versions that did not
    /// report it.
    #[serde(default)]
    pub full_text_bytes: usize,
    /// The backend whose text was kept: `native` or `pdftotext`.
    pub extractor: String,
    /// Why that backend's text was kept, when there is a reason to report: it scored higher than
    /// the other's, the other backend failed, or native text was very short and `pdftotext` was
    /// not available.
    pub fallback_used: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct DocumentStatusResponse {
    extract: ExtractStatus,
}

#[derive(Debug, Clone, Serialize)]
struct ExtractStatus {
    available: bool,
    extractors: Vec<ExtractorStatus>,
    configured_order: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct ExtractorStatus {
    name: String,
    available: bool,
    quality: String,
}

#[derive(Debug, Error)]
enum DocumentError {
    #[error("provide exactly one of url or path")]
    InvalidSource,
    #[error("url must start with http:// or https://")]
    InvalidUrl,
    #[error("document source must be a PDF for this extractor; this one is {0}")]
    UnsupportedDocument(String),
    #[error("document download failed: {0}")]
    Download(String),
    #[error("document download failed: the server answered with HTTP status {0}")]
    HttpStatus(reqwest::StatusCode),
    #[error("document download timed out after {0} ms")]
    DownloadTimeout(u64),
    #[error("document is larger than the download limit of {0} bytes")]
    DownloadTooLarge(u64),
    #[error("I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("no extractor could read the PDF; native: {native}; pdftotext: {pdftotext}")]
    ExtractorsFailed {
        native: extract::ExtractorError,
        pdftotext: extract::ExtractorError,
    },
}

/// Extract a local PDF through the document capability without model participation.
///
/// Blocks the calling thread. A native extractor that exceeds its time limit cannot be
/// interrupted; it is left behind on its own thread.
///
/// # Errors
///
/// Returns an error when the runtime or scratch directory cannot be created, the path is empty or
/// unreadable, the file neither looks like a PDF nor is named `.pdf`, or neither native extraction
/// nor `pdftotext` can read it within 30 seconds each. Text over 20 MiB is truncated, not an error.
pub fn extract_document_path(path: &Path) -> Result<ExtractResponse, String> {
    let request = ExtractRequest {
        url: None,
        path: Some(path.to_path_buf()),
        max_bytes: None,
        max_download_bytes: None,
        timeout_ms: None,
    };
    run_to_completion(extract_async(request, None))
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())
}

/// Block on `work` with a runtime of its own, without waiting for blocking work it left behind.
///
/// The runtime gets its own thread, so that the caller may itself be on a runtime.
fn run_to_completion<T: Send>(work: impl Future<Output = T> + Send) -> std::io::Result<T> {
    let run = || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let output = runtime.block_on(work);
        // Dropping the runtime would wait for an extractor that never returns.
        runtime.shutdown_background();
        Ok(output)
    };
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("bcode-document".to_owned())
            .spawn_scoped(scope, run)?
            .join()
            .unwrap_or_else(|_| Err(std::io::Error::other("document extraction panicked")))
    })
}

/// Extract a PDF from the request's local path or URL.
///
/// Dropping the future ends a running `pdftotext`. The native extractor cannot be interrupted: it
/// runs on a blocking thread, which finishes on its own after a drop or timeout.
///
/// # Errors
///
/// Returns an error for an invalid source, a failed, refused (HTTP status), oversized or timed-out
/// download, I/O failure, input that is not a PDF, or when every extractor failed. Text exceeding
/// `max_bytes` is not an error.
///
/// # Panics
///
/// Panics if not polled within a Tokio runtime that has I/O and time enabled.
pub async fn extract_document(request: ExtractRequest) -> Result<ExtractResponse, String> {
    extract_async(request, None)
        .await
        .map_err(|error| error.to_string())
}

async fn extract_async(
    request: ExtractRequest,
    progress: Option<ProgressReporter>,
) -> Result<ExtractResponse, DocumentError> {
    let source = source(&request)?;
    let scratch = document_scratch_directory()?;
    let max_bytes = request
        .max_bytes
        .unwrap_or(DEFAULT_MAX_BYTES)
        .clamp(1, MAX_BYTES);
    let timeout_ms = request.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS).max(1);
    let (document_path, content_type) = match &source {
        DocumentSource::Url(url) => {
            if let Some(progress) = &progress {
                progress.emit(format!("document download started: {url}"));
            }
            let limits = download::Limits {
                max_bytes: request
                    .max_download_bytes
                    .unwrap_or(MAX_DOWNLOAD_BYTES)
                    .clamp(1, MAX_DOWNLOAD_BYTES),
                timeout_ms,
            };
            let download = download::download(url, scratch.path(), limits).await?;
            if let Some(progress) = &progress {
                progress.emit(format!("document received {} bytes", download.bytes));
            }
            (download.path, download.content_type)
        }
        DocumentSource::Path(path) => {
            if let Some(progress) = &progress {
                progress.emit_path("document source path", path);
            }
            (path.clone(), None)
        }
    };
    require_pdf(&document_path, content_type.as_deref()).await?;
    if let Some(progress) = &progress {
        progress.emit("document text extraction started");
    }
    let extraction = extract::extract_pdf_text(
        &document_path,
        &scratch.path().join("extracted.txt"),
        OsStr::new(extract::PDFTOTEXT),
        timeout_ms,
    )
    .await?;
    let full_text_bytes = extraction.text.len();
    let truncated = full_text_bytes > max_bytes;
    let mut text = extraction.text;
    text.truncate(text.floor_char_boundary(max_bytes));
    if let Some(progress) = &progress {
        progress.emit(format!(
            "document text extracted by {}: {full_text_bytes} bytes{}",
            extraction.extractor,
            if truncated { " (truncated)" } else { "" }
        ));
    }
    Ok(ExtractResponse {
        source: source.as_string(),
        content_type: "application/pdf".to_string(),
        artifact_kind: "document_extraction".to_string(),
        text_bytes: text.len(),
        full_text_bytes,
        text,
        truncated,
        extractor: extraction.extractor.to_owned(),
        fallback_used: extraction.fallback_used,
    })
}

/// Refuse a file that is not a PDF.
///
/// Its content decides first, then the type the server declared, and the name only when that type
/// says nothing.
async fn require_pdf(path: &Path, content_type: Option<&str>) -> Result<(), DocumentError> {
    // Readers accept a header anywhere in the first 1024 bytes.
    let mut head = Vec::new();
    tokio::fs::File::open(path)
        .await?
        .take(1024)
        .read_to_end(&mut head)
        .await?;
    if head.windows(5).any(|window| window == b"%PDF-") {
        return Ok(());
    }
    let media_type = content_type
        .and_then(|value| value.split(';').next())
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match media_type.as_str() {
        "application/pdf" | "application/x-pdf" => Ok(()),
        "" | "application/octet-stream" | "binary/octet-stream" => {
            if path
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"))
            {
                Ok(())
            } else {
                Err(DocumentError::UnsupportedDocument(
                    "of an unknown type".to_owned(),
                ))
            }
        }
        _ => Err(DocumentError::UnsupportedDocument(media_type)),
    }
}

#[derive(Debug, Clone)]
enum DocumentSource {
    Url(String),
    Path(PathBuf),
}

impl DocumentSource {
    fn as_string(&self) -> String {
        match self {
            Self::Url(url) => url.clone(),
            Self::Path(path) => path.display().to_string(),
        }
    }
}

fn source(request: &ExtractRequest) -> Result<DocumentSource, DocumentError> {
    let url = request.url.as_ref().filter(|url| !url.is_empty());
    let path = request
        .path
        .as_ref()
        .filter(|path| !path.as_os_str().is_empty());
    match (url, path) {
        (Some(url), None) => {
            if url.starts_with("http://") || url.starts_with("https://") {
                Ok(DocumentSource::Url(url.clone()))
            } else {
                Err(DocumentError::InvalidUrl)
            }
        }
        (None, Some(path)) => Ok(DocumentSource::Path(path.clone())),
        _ => Err(DocumentError::InvalidSource),
    }
}

fn pdftotext_available() -> bool {
    Command::new(extract::PDFTOTEXT)
        .arg("-v")
        .output()
        .is_ok_and(|output| output.status.success() || !output.stderr.is_empty())
}

fn document_scratch_directory() -> Result<tempfile::TempDir, DocumentError> {
    tempfile::Builder::new()
        .prefix("bcode-document-")
        .tempdir()
        .map_err(DocumentError::Io)
}

fn list_tools() -> ToolList {
    ToolList::with_runtime_stable_discovery(
        vec![extract_tool_definition(), status_tool_definition()],
        |_tool| bcode_tool::ToolDiscoveryPolicy::new(true),
    )
}

fn extract_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: "document.extract".to_string(),
        description: "Extract text from PDF documents using native Rust extraction with optional pdftotext fallback.".to_string(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "url": { "type": "string", "description": "HTTP(S) PDF URL. Provide exactly one nonempty url or path; omit or leave empty when using path." },
                "path": { "type": "string", "description": "Local PDF path. Provide exactly one nonempty path or url; omit or leave empty when using url." },
                "max_bytes": { "type": "integer", "minimum": 1, "maximum": MAX_BYTES, "description": "Most bytes of extracted text to return. Longer text is cut and marked truncated." },
                "max_download_bytes": { "type": "integer", "minimum": 1, "maximum": MAX_DOWNLOAD_BYTES, "description": "Largest file to download. A larger file is refused." },
                "timeout_ms": { "type": "integer", "minimum": 1, "description": "Time limit of the download, and of each extractor. Defaults to 30000." }
            }
        }),
    }
}

fn status_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: "document.status".to_string(),
        description: "Report available document extraction backends.".to_string(),
        input_schema: json!({
            "type": "object",
            "properties": {}
        }),
    }
}

fn request_visual_payload(operation: &str, arguments: &serde_json::Value) -> serde_json::Value {
    let mut payload = arguments.as_object().cloned().unwrap_or_default();
    payload.insert(
        "operation".to_owned(),
        serde_json::Value::String(operation.to_owned()),
    );
    serde_json::Value::Object(payload)
}

fn invoke_status(tool_call_id: &str) -> ToolInvocationResponse {
    json_tool_response_with_artifact(
        &status_response(),
        tool_call_id,
        "status",
        DOCUMENT_STATUS_SCHEMA,
        "Document extractors",
    )
}

fn status_response() -> DocumentStatusResponse {
    let extractors = vec![
        ExtractorStatus {
            name: "native".to_string(),
            available: true,
            quality: "built_in".to_string(),
        },
        ExtractorStatus {
            name: "pdftotext".to_string(),
            available: pdftotext_available(),
            quality: "external_optional".to_string(),
        },
    ];
    DocumentStatusResponse {
        extract: ExtractStatus {
            available: true,
            configured_order: vec!["native".to_string(), "pdftotext".to_string()],
            extractors,
        },
    }
}

fn json_tool_response_with_artifact<T: Serialize>(
    value: &T,
    tool_call_id: &str,
    artifact_suffix: &str,
    schema: &str,
    title: &str,
) -> ToolInvocationResponse {
    match serde_json::to_string_pretty(value).and_then(|output| {
        let payload = serde_json::to_value(value)?;
        Ok((output, payload))
    }) {
        Ok((output, payload)) => ToolInvocationResponse {
            output,
            is_error: false,
            content: Vec::new(),
            full_output: None,
            result: Some(ToolInvocationResult::Artifact {
                artifact: ToolArtifact {
                    artifact_id: format!("{tool_call_id}-document-{artifact_suffix}"),
                    producer_plugin_id: DOCUMENT_PLUGIN_ID.to_string(),
                    schema: schema.to_string(),
                    schema_version: 1,
                    tool_call_id: Some(tool_call_id.to_string()),
                    title: Some(title.to_string()),
                    metadata: payload,
                    refs: Vec::new(),
                },
            }),
        },
        Err(error) => tool_error(error.to_string()),
    }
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

/// Registrations of the plugin's frontend component, which is separate from [`DocumentPlugin`].
///
/// With the `tui` feature this is the terminal UI registry; without it there are none.
#[must_use]
pub fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    #[cfg(feature = "tui")]
    {
        bcode_plugin_sdk::definition::ProductRegistrations {
            frontend: Some(document_tui_registry),
            ..bcode_plugin_sdk::definition::ProductRegistrations::default()
        }
    }
    #[cfg(not(feature = "tui"))]
    {
        bcode_plugin_sdk::definition::ProductRegistrations::default()
    }
}

bcode_plugin_sdk::declared_plugin!(
    DocumentPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [(
        bcode_tool::contract::SERVICE_DESCRIPTOR,
        bcode_tool::bpdl::SERVICE_PACKAGES
    )],
    frontend = product_registrations(),
);

/// Terminal UI registry with the adapter that renders the request, extraction result and status
/// cards declared in the plugin manifest.
#[cfg(feature = "tui")]
#[must_use]
pub fn document_tui_registry() -> bcode_plugin_sdk::tui::PluginTuiRegistry {
    let mut registry = bcode_plugin_sdk::tui::PluginTuiRegistry::default();
    registry.register_visual_adapter(
        [
            "document-request-card",
            "document-extract-result-card",
            "document-status-card",
        ],
        Box::new(document_tui::DocumentTuiVisualAdapter),
    );
    registry
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deactivation_releases_runtime_work() {
        let plugin = DocumentPlugin::default();
        let task = plugin
            .runtime
            .get()
            .expect("runtime")
            .spawn(std::future::pending::<()>());
        let host = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("host runtime");
        host.block_on(plugin.runtime.release(Duration::from_secs(5)))
            .expect("shutdown");
        assert!(task.is_finished());
        assert!(plugin.runtime.get().unwrap().block_on(async {}).is_err());
        host.block_on(plugin.runtime.release(Duration::from_secs(5)))
            .expect("idempotent shutdown");
    }

    #[test]
    fn document_tools_emit_request_contributions() {
        for definition in [extract_tool_definition(), status_tool_definition()] {
            let encoded = serde_json::to_value(definition).expect("tool definition encodes");
            assert!(encoded.get("ui").is_none());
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
    fn document_owner_prepares_mixed_permission_policy() {
        for (definition, arguments, expected_permission) in [
            (status_tool_definition(), serde_json::Value::Null, false),
            (
                extract_tool_definition(),
                serde_json::json!({"path": "report.pdf"}),
                true,
            ),
        ] {
            let request = bcode_tool::ToolPreparationRequest {
                invocation: bcode_tool::ToolInvocationDescriptor {
                    invocation_id: "call".to_owned(),
                    tool_name: definition.name.clone(),
                    arguments,
                },
                host_context: workspace_context(Path::new("/tmp/workspace")),
            };
            let policy = document_policy_operation(&request, &definition).expect("document policy");
            assert_eq!(policy.requires_permission, expected_permission);
            let descriptor =
                serde_json::from_value::<DocumentPreparationDescriptor>(policy.descriptor)
                    .expect("Document descriptor");
            assert_eq!(
                descriptor.workspace_root,
                Some(PathBuf::from("/tmp/workspace"))
            );
            if expected_permission {
                assert_eq!(
                    descriptor.source_path,
                    Some(PathBuf::from("/tmp/workspace/report.pdf"))
                );
                assert_eq!(
                    policy.operation,
                    bcode_plugin_sdk::ToolPolicyOperation::Read {
                        paths: vec!["/tmp/workspace/report.pdf".to_owned()],
                    }
                );
            }
        }
    }

    #[test]
    fn document_relative_source_requires_workspace_context() {
        let definition = extract_tool_definition();
        let request = bcode_tool::ToolPreparationRequest {
            invocation: bcode_tool::ToolInvocationDescriptor {
                invocation_id: "call".to_owned(),
                tool_name: definition.name.clone(),
                arguments: serde_json::json!({"path": "report.pdf"}),
            },
            host_context: Vec::new(),
        };

        let error = document_policy_operation(&request, &definition)
            .expect_err("relative source without workspace");

        assert!(error.contains("requires workspace host context"));
    }

    #[test]
    fn document_invocation_uses_prepared_local_source_path() {
        let mut request = ExtractRequest {
            url: None,
            path: Some(PathBuf::from("report.pdf")),
            max_bytes: None,
            max_download_bytes: None,
            timeout_ms: None,
        };
        let descriptor = DocumentPreparationDescriptor {
            workspace_root: Some(PathBuf::from("/tmp/workspace")),
            source_path: Some(PathBuf::from("/tmp/workspace/report.pdf")),
        };

        apply_document_preparation(&mut request, &descriptor).expect("apply preparation");

        assert_eq!(
            request.path,
            Some(PathBuf::from("/tmp/workspace/report.pdf"))
        );
    }

    #[test]
    fn document_invocation_rejects_missing_local_source_descriptor() {
        let mut request = ExtractRequest {
            url: None,
            path: Some(PathBuf::from("report.pdf")),
            max_bytes: None,
            max_download_bytes: None,
            timeout_ms: None,
        };

        let error =
            apply_document_preparation(&mut request, &DocumentPreparationDescriptor::default())
                .expect_err("missing prepared source");

        assert!(error.contains("missing the local source path"));
    }

    #[test]
    fn progress_uses_neutral_invocation_lifecycle_contract() {
        let event = progress_lifecycle_event("document-call", 5, "extracting".to_owned());
        let encoded = serde_json::to_vec(&event).expect("lifecycle should encode");
        let decoded: ToolInvocationLifecycleEvent =
            serde_json::from_slice(&encoded).expect("lifecycle should decode");
        assert_eq!(decoded.invocation_id, "document-call");
        assert_eq!(decoded.sequence, 5);
        assert_eq!(decoded.stage, ToolInvocationLifecycleStage::Progress);
        assert_eq!(decoded.message.as_deref(), Some("extracting"));
    }

    #[test]
    fn source_requires_exactly_one_input() {
        assert!(
            source(&ExtractRequest {
                url: None,
                path: None,
                max_bytes: None,
                max_download_bytes: None,
                timeout_ms: None
            })
            .is_err()
        );
        assert!(
            source(&ExtractRequest {
                url: Some("https://example.com/a.pdf".to_string()),
                path: Some(PathBuf::from("a.pdf")),
                max_bytes: None,
                max_download_bytes: None,
                timeout_ms: None,
            })
            .is_err()
        );
    }

    #[test]
    fn empty_unused_source_survives_preparation_and_invocation() {
        for (arguments, expected_operation, expected_source) in [
            (
                json!({"path": "report.pdf", "url": ""}),
                bcode_plugin_sdk::ToolPolicyOperation::Read {
                    paths: vec!["/tmp/workspace/report.pdf".to_owned()],
                },
                "/tmp/workspace/report.pdf",
            ),
            (
                json!({"path": "", "url": "https://example.com/report.pdf"}),
                bcode_plugin_sdk::ToolPolicyOperation::Web {
                    url: Some("https://example.com/report.pdf".to_owned()),
                },
                "https://example.com/report.pdf",
            ),
        ] {
            let definition = extract_tool_definition();
            let request = bcode_tool::ToolPreparationRequest {
                invocation: bcode_tool::ToolInvocationDescriptor {
                    invocation_id: "call".to_owned(),
                    tool_name: definition.name.clone(),
                    arguments: arguments.clone(),
                },
                host_context: workspace_context(Path::new("/tmp/workspace")),
            };
            let policy = document_policy_operation(&request, &definition).expect("document policy");
            assert!(policy.requires_permission);
            assert_eq!(policy.operation, expected_operation);
            let descriptor = serde_json::from_value(policy.descriptor).expect("descriptor");
            let mut extract = serde_json::from_value(arguments).expect("extract request");
            apply_document_preparation(&mut extract, &descriptor).expect("apply preparation");
            assert_eq!(
                source(&extract).expect("source").as_string(),
                expected_source
            );
        }
    }

    #[test]
    fn source_rejects_empty_inputs() {
        for arguments in [
            json!({"url": "", "path": ""}),
            json!({"url": ""}),
            json!({"path": ""}),
            json!({"url": null, "path": ""}),
            json!({"url": "", "path": null}),
        ] {
            let request = serde_json::from_value(arguments).expect("extract request");
            assert!(matches!(
                source(&request),
                Err(DocumentError::InvalidSource)
            ));
        }
    }

    #[test]
    fn source_accepts_http_pdf_url() {
        let result = source(&ExtractRequest {
            url: Some("https://example.com/a.pdf".to_string()),
            path: None,
            max_bytes: None,
            max_download_bytes: None,
            timeout_ms: None,
        })
        .expect("url source");
        assert_eq!(result.as_string(), "https://example.com/a.pdf");
    }

    #[test]
    fn document_scratch_directory_is_removed_on_drop() {
        let directory = document_scratch_directory().expect("document scratch directory");
        let path = directory.path().to_path_buf();
        std::fs::write(path.join("source.pdf"), b"fixture").expect("scratch fixture");

        drop(directory);

        assert!(!path.exists());
    }

    #[test]
    fn extraction_payload_omits_scratch_and_host_artifact_paths() {
        let response = ExtractResponse {
            source: "https://example.com/report.pdf".to_owned(),
            content_type: "application/pdf".to_owned(),
            artifact_kind: "document_extraction".to_owned(),
            text: "extracted".to_owned(),
            truncated: false,
            text_bytes: 9,
            full_text_bytes: 9,
            extractor: "native".to_owned(),
            fallback_used: None,
        };

        let payload = serde_json::to_value(response).expect("extract response");

        assert_eq!(payload["source"], "https://example.com/report.pdf");
        for removed in ["artifact_scope", "document_path", "text_path"] {
            assert!(
                !payload
                    .as_object()
                    .expect("response object")
                    .contains_key(removed)
            );
        }
    }

    #[test]
    fn native_extractor_is_available_by_default() {
        let status = status_response();
        assert!(status.extract.available);
        assert!(
            status
                .extract
                .extractors
                .iter()
                .any(|extractor| extractor.name == "native" && extractor.available)
        );
    }
}
