#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Pi JSONL session import provider plugin.

use bcode_config::SessionImportPathMode;
use bcode_plugin_sdk::path::display_from_current_dir;
use bcode_session_import::{
    DiscoverImportableSessionsRequest, DiscoverImportableSessionsResponse, ImportFailure,
    ImportSourceInfo, ImportWarning, ImportableSession, ImportableSessionEvent,
    ImportableSessionEventKind, ImportableSessionStatus, ImportableSessionSummary,
    ListImportSourcesResponse, LoadImportableSessionRequest, SessionImportService,
};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use serde_json::Value;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const MANIFEST: &str = include_str!("../bcode-plugin.toml");
const SOURCE_ID: &str = "pi";
const SOURCE_DISPLAY_NAME: &str = "Pi";
const IMAGE_MARKER: &str = "[image not imported]";
const DISCOVERY_LINE_BUDGET: usize = 2_000;
const TITLE_MAX_CHARS: usize = 120;

/// Pi session import provider plugin.
#[derive(Default)]
pub struct PiSessionImportPlugin;

impl Plugin for PiSessionImportPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn bcode_session_import::contract::v1::SessionImport>();
    }
}

impl bcode_session_import::contract::v1::SessionImport for PiSessionImportPlugin {
    /// The sources this provider exposes.
    ///
    /// # Errors
    ///
    /// Never fails.
    async fn list_sources(&self, _cx: &Call) -> author::Result<ListImportSourcesResponse> {
        Ok(SessionImportService::list_sources(&PiSource).await)
    }

    /// Discover importable sessions.
    ///
    /// Nothing is discovered when Pi import is disabled in the configuration. A configuration that
    /// cannot be loaded counts as enabled, with only the default sessions path.
    ///
    /// Only `.jsonl` files directly inside the subdirectories of a sessions path are found, and
    /// files that cannot be read as UTF-8 text are left out. A requested working directory keeps
    /// only sessions that recorded the same path; symlinks and relative paths are not resolved.
    ///
    /// # Errors
    ///
    /// The inner result is a `discover_failed` failure when a configured sessions path that exists
    /// cannot be scanned and the request does not include diagnostics. With diagnostics, the scan
    /// failure is listed as a diagnostic entry instead. The outer result is always `Ok`.
    async fn discover_sessions(
        &self,
        _cx: &Call,
        request: DiscoverImportableSessionsRequest,
    ) -> author::Result<Result<DiscoverImportableSessionsResponse, ImportFailure>> {
        Ok(SessionImportService::discover_sessions(&PiSource, request).await)
    }

    /// Load one session for a one-time import.
    ///
    /// The file at the locator is loaded even when Pi import is disabled, and the requested
    /// `external_session_id` is ignored.
    ///
    /// # Errors
    ///
    /// The inner result is an `unsupported_source` failure when the request names a source other
    /// than `pi`, and a `load_failed` failure when the file at the locator cannot be opened or
    /// read as UTF-8 text. Lines that are not valid JSON do not fail the load. The outer result is
    /// always `Ok`.
    async fn load_session(
        &self,
        _cx: &Call,
        request: LoadImportableSessionRequest,
    ) -> author::Result<Result<ImportableSession, ImportFailure>> {
        Ok(SessionImportService::load_session(&PiSource, request).await)
    }
}

/// The Pi source behind the generated session-import provider.
struct PiSource;

impl SessionImportService for PiSource {
    fn list_sources(&self) -> Reply<'_, ListImportSourcesResponse> {
        Box::pin(std::future::ready(ListImportSourcesResponse {
            sources: vec![ImportSourceInfo {
                source_id: SOURCE_ID.to_string(),
                display_name: SOURCE_DISPLAY_NAME.to_string(),
                description: Some("Pi JSONL session history".to_string()),
            }],
        }))
    }

    fn discover_sessions(
        &self,
        request: DiscoverImportableSessionsRequest,
    ) -> Reply<'_, Result<DiscoverImportableSessionsResponse, ImportFailure>> {
        Box::pin(std::future::ready(discover_sessions(&request)))
    }

    fn load_session(
        &self,
        request: LoadImportableSessionRequest,
    ) -> Reply<'_, Result<ImportableSession, ImportFailure>> {
        Box::pin(std::future::ready(load_session(request)))
    }
}

type Reply<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

fn discover_sessions(
    request: &DiscoverImportableSessionsRequest,
) -> Result<DiscoverImportableSessionsResponse, ImportFailure> {
    if !pi_import_enabled() {
        return Ok(DiscoverImportableSessionsResponse {
            sessions: Vec::new(),
        });
    }
    discover_pi_sessions(
        request.working_directory.as_deref().map(Path::new),
        request.include_diagnostics,
    )
    .map(|sessions| DiscoverImportableSessionsResponse { sessions })
    .map_err(|error| ImportFailure::new("discover_failed", error.to_string()))
}

fn load_session(request: LoadImportableSessionRequest) -> Result<ImportableSession, ImportFailure> {
    if request.source_id != SOURCE_ID {
        return Err(ImportFailure::new(
            "unsupported_source",
            "unsupported import source",
        ));
    }
    load_pi_session(&PathBuf::from(request.locator))
        .map_err(|error| ImportFailure::new("load_failed", error.to_string()))
}

fn discover_pi_sessions(
    working_directory: Option<&Path>,
    include_diagnostics: bool,
) -> Result<Vec<ImportableSessionSummary>, std::io::Error> {
    let mut sessions = Vec::new();
    for root in configured_session_roots() {
        if !root.exists() {
            if include_diagnostics {
                sessions.push(diagnostic_summary(
                    &root,
                    "missing_path",
                    format!(
                        "Pi sessions path does not exist: {}",
                        display_from_current_dir(&root)
                    ),
                ));
            }
            continue;
        }
        if let Err(error) = discover_root_sessions(&root, working_directory, &mut sessions) {
            if include_diagnostics {
                sessions.push(diagnostic_summary(
                    &root,
                    "scan_failed",
                    format!(
                        "failed to scan Pi sessions path {}: {error}",
                        display_from_current_dir(&root)
                    ),
                ));
                continue;
            }
            return Err(error);
        }
    }
    sessions.sort_by(|left, right| {
        right
            .updated_at_ms
            .cmp(&left.updated_at_ms)
            .then_with(|| right.created_at_ms.cmp(&left.created_at_ms))
            .then_with(|| left.external_session_id.cmp(&right.external_session_id))
    });
    Ok(sessions)
}

fn discover_root_sessions(
    root: &Path,
    working_directory: Option<&Path>,
    sessions: &mut Vec<ImportableSessionSummary>,
) -> Result<(), std::io::Error> {
    for entry in fs::read_dir(root)? {
        let project_dir = entry?.path();
        if !project_dir.is_dir()
            || project_dir.file_name().and_then(|name| name.to_str()) == Some("subagent-artifacts")
        {
            continue;
        }
        for file in fs::read_dir(project_dir)? {
            let path = file?.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                continue;
            }
            let Ok(summary) = read_summary(&path) else {
                continue;
            };
            if let Some(working_directory) = working_directory
                && summary.working_directory.as_deref().map(Path::new) != Some(working_directory)
            {
                continue;
            }
            sessions.push(summary);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn load_pi_session(path: &Path) -> Result<ImportableSession, std::io::Error> {
    let summary = read_summary(path)?;
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut events = Vec::new();
    let mut warnings = Vec::new();
    let mut skipped_thinking = 0_u64;
    let mut skipped_images = 0_u64;
    let mut malformed_lines = 0_u64;
    let mut current_model: Option<(String, String)> = None;

    for line in reader.lines() {
        let line = line?;
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            malformed_lines = malformed_lines.saturating_add(1);
            continue;
        };
        if let Some(usage_event) = maybe_usage_event(&value) {
            events.push(usage_event);
        }
        match value.get("type").and_then(Value::as_str) {
            Some("model_change") => {
                if let (Some(provider), Some(model)) = (
                    string_field(&value, "provider"),
                    string_field(&value, "modelId"),
                ) {
                    current_model = Some((provider.clone(), model.clone()));
                    events.push(import_event(
                        &value,
                        ImportableSessionEventKind::ModelChanged { provider, model },
                    ));
                }
            }
            Some("custom") => {
                if value.get("customType").and_then(Value::as_str) == Some("agent-mode")
                    && let Some(mode) = value.pointer("/data/mode").and_then(Value::as_str)
                {
                    events.push(import_event(
                        &value,
                        ImportableSessionEventKind::AgentChanged {
                            agent_id: mode.to_string(),
                        },
                    ));
                }
            }
            Some("compaction") => {
                if let Some(summary) = string_field(&value, "summary") {
                    events.push(import_event(
                        &value,
                        ImportableSessionEventKind::ContextCompacted { summary },
                    ));
                }
            }
            Some("message") => {
                let Some(message) = value.get("message") else {
                    continue;
                };
                match message.get("role").and_then(Value::as_str) {
                    Some("user") => {
                        let (text, images) = content_text_and_images(message.get("content"));
                        skipped_images = skipped_images.saturating_add(images);
                        let text = with_image_markers(text, images);
                        if !text.trim().is_empty() {
                            events.push(import_event(
                                &value,
                                ImportableSessionEventKind::UserMessage { text },
                            ));
                        }
                    }
                    Some("assistant") => {
                        // A reply names its own model, which can run without a `model_change`.
                        let model =
                            string_field(message, "provider").zip(string_field(message, "model"));
                        if let Some((provider, model)) =
                            model.filter(|model| current_model.as_ref() != Some(model))
                        {
                            current_model = Some((provider.clone(), model.clone()));
                            events.push(import_event(
                                &value,
                                ImportableSessionEventKind::ModelChanged { provider, model },
                            ));
                        }
                        if let Some(blocks) = message.get("content").and_then(Value::as_array) {
                            let mut text = String::new();
                            for block in blocks {
                                match block.get("type").and_then(Value::as_str) {
                                    Some("text") => append_text(
                                        &mut text,
                                        block
                                            .get("text")
                                            .and_then(Value::as_str)
                                            .unwrap_or_default(),
                                    ),
                                    Some("thinking") => {
                                        if let Some(thinking) = block
                                            .get("thinking")
                                            .or_else(|| block.get("text"))
                                            .and_then(Value::as_str)
                                            .filter(|thinking| !thinking.trim().is_empty())
                                        {
                                            events.push(import_event(
                                                &value,
                                                ImportableSessionEventKind::AssistantReasoningMessage {
                                                    text: thinking.to_string(),
                                                },
                                            ));
                                        }
                                        skipped_thinking = skipped_thinking.saturating_add(1);
                                    }
                                    Some("toolCall") => {
                                        if !text.trim().is_empty() {
                                            events.push(import_event(
                                                &value,
                                                ImportableSessionEventKind::AssistantMessage {
                                                    text: std::mem::take(&mut text),
                                                },
                                            ));
                                        }
                                        let tool_call_id = string_field(block, "id")
                                            .unwrap_or_else(|| "unknown".to_string());
                                        let tool_name = string_field(block, "name")
                                            .unwrap_or_else(|| "unknown".to_string());
                                        let arguments_json = block
                                            .get("arguments")
                                            .map_or_else(|| "{}".to_string(), ToString::to_string);
                                        events.push(import_event(
                                            &value,
                                            ImportableSessionEventKind::ToolCallRequested {
                                                tool_call_id,
                                                tool_name,
                                                arguments_json,
                                            },
                                        ));
                                    }
                                    Some("image") => {
                                        events.push(import_event(
                                            &value,
                                            ImportableSessionEventKind::SystemMessage {
                                                text:
                                                    "[An image of this Pi reply was not imported]"
                                                        .to_owned(),
                                            },
                                        ));
                                        skipped_images = skipped_images.saturating_add(1);
                                    }
                                    Some(other) => warnings.push(ImportWarning::new(
                                        "unknown_assistant_block",
                                        format!("unknown Pi assistant content block: {other}"),
                                    )),
                                    None => {}
                                }
                            }
                            if !text.trim().is_empty() {
                                events.push(import_event(
                                    &value,
                                    ImportableSessionEventKind::AssistantMessage { text },
                                ));
                            }
                        }
                    }
                    Some("toolResult") => {
                        let (result, images) = content_text_and_images(message.get("content"));
                        skipped_images = skipped_images.saturating_add(images);
                        let result = with_image_markers(result, images);
                        let tool_call_id =
                            string_field(message, "toolCallId").unwrap_or_else(|| {
                                string_field(&value, "id").unwrap_or_else(|| "unknown".to_string())
                            });
                        let is_error = message
                            .get("isError")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        events.push(import_event(
                            &value,
                            ImportableSessionEventKind::ToolCallFinished {
                                tool_call_id,
                                result,
                                is_error,
                            },
                        ));
                    }
                    Some(other) => warnings.push(ImportWarning::new(
                        "unknown_message_role",
                        format!("unknown Pi message role: {other}"),
                    )),
                    None => {}
                }
            }
            _ => {}
        }
    }

    if skipped_thinking > 0 {
        warnings.push(ImportWarning::counted(
            "imported_thinking",
            "imported Pi thinking blocks as reasoning history",
            skipped_thinking,
        ));
    }
    if skipped_images > 0 {
        warnings.push(ImportWarning::counted(
            "images_not_imported",
            "Pi images shown as a marker only",
            skipped_images,
        ));
    }
    if malformed_lines > 0 {
        warnings.push(ImportWarning::counted(
            "malformed_json",
            "skipped malformed Pi JSONL lines",
            malformed_lines,
        ));
    }

    Ok(ImportableSession {
        summary,
        events,
        warnings,
    })
}

fn read_summary(path: &Path) -> Result<ImportableSessionSummary, std::io::Error> {
    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut first = String::new();
    reader.read_line(&mut first)?;
    let header = serde_json::from_str::<Value>(&first).unwrap_or(Value::Null);
    let external_session_id = string_field(&header, "id").unwrap_or_else(|| {
        path.file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("unknown")
            .to_string()
    });
    let created_at_ms =
        string_field(&header, "timestamp").and_then(|timestamp| parse_iso_timestamp_ms(&timestamp));
    let working_directory = string_field(&header, "cwd");
    let mut title = None;
    let mut first_user = None;
    let mut message_count = 0_u64;

    for (index, line) in reader.lines().enumerate() {
        let Ok(value) = serde_json::from_str::<Value>(&line?) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) == Some("message") {
            message_count = message_count.saturating_add(1);
        }
        if index >= DISCOVERY_LINE_BUDGET || (title.is_some() && first_user.is_some()) {
            continue;
        }
        match value.get("type").and_then(Value::as_str) {
            Some("session_info") => {
                title = string_field(&value, "name").filter(|name| !name.trim().is_empty());
            }
            Some("message") if first_user.is_none() => {
                let Some(message) = value.get("message") else {
                    continue;
                };
                if message.get("role").and_then(Value::as_str) == Some("user") {
                    let (text, _) = content_text_and_images(message.get("content"));
                    let text = text.trim();
                    if !text.is_empty() && !text.starts_with('<') {
                        first_user = Some(truncate_title(text));
                    }
                }
            }
            _ => {}
        }
    }

    let updated_at_ms = fs::metadata(path)
        .ok()
        .and_then(|metadata| metadata.modified().ok())
        .and_then(system_time_ms);
    Ok(ImportableSessionSummary {
        source_id: SOURCE_ID.to_string(),
        source_display_name: SOURCE_DISPLAY_NAME.to_string(),
        external_session_id,
        locator: path.to_string_lossy().into_owned(),
        title: title.or(first_user).or_else(|| {
            working_directory
                .as_ref()
                .and_then(|cwd| Path::new(cwd).file_name())
                .and_then(|name| name.to_str())
                .map(ToString::to_string)
        }),
        working_directory,
        created_at_ms,
        updated_at_ms,
        message_count: Some(message_count),
        status: ImportableSessionStatus::Available,
        warnings: Vec::new(),
    })
}

fn diagnostic_summary(root: &Path, code: &str, message: String) -> ImportableSessionSummary {
    ImportableSessionSummary {
        source_id: SOURCE_ID.to_string(),
        source_display_name: SOURCE_DISPLAY_NAME.to_string(),
        external_session_id: format!("diagnostic:{}", root.display()),
        locator: root.to_string_lossy().into_owned(),
        title: Some(message.clone()),
        working_directory: None,
        created_at_ms: None,
        updated_at_ms: None,
        message_count: None,
        status: ImportableSessionStatus::Diagnostic,
        warnings: vec![ImportWarning::new(code, message)],
    }
}

/// The text of a message, and how many images it has.
fn content_text_and_images(content: Option<&Value>) -> (String, u64) {
    match content {
        Some(Value::String(text)) => (text.clone(), 0),
        Some(Value::Array(blocks)) => {
            let mut text = String::new();
            let mut images = 0_u64;
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => append_text(
                        &mut text,
                        block
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or_default(),
                    ),
                    Some("image") => images = images.saturating_add(1),
                    _ => {}
                }
            }
            (text, images)
        }
        _ => (String::new(), 0),
    }
}

/// Mark the images in the message they belong to, so a prompt of only an image stays a prompt.
fn with_image_markers(mut text: String, images: u64) -> String {
    for _ in 0..images {
        append_text(&mut text, IMAGE_MARKER);
    }
    text
}

fn maybe_usage_event(source: &Value) -> Option<ImportableSessionEvent> {
    let usage = source.get("usage")?;
    let token = |name: &str| {
        usage
            .get(name)
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
    };
    let event = ImportableSessionEventKind::ModelUsage {
        input_tokens: token("inputTokens").or_else(|| token("promptTokens")),
        output_tokens: token("outputTokens").or_else(|| token("completionTokens")),
        total_tokens: token("totalTokens"),
        cached_input_tokens: token("cachedInputTokens"),
        cache_write_input_tokens: token("cacheWriteInputTokens"),
        reasoning_tokens: token("reasoningTokens"),
    };
    Some(import_event(source, event))
}

fn import_event(source: &Value, kind: ImportableSessionEventKind) -> ImportableSessionEvent {
    ImportableSessionEvent {
        external_event_id: string_field(source, "id"),
        timestamp_ms: string_field(source, "timestamp")
            .and_then(|timestamp| parse_iso_timestamp_ms(&timestamp)),
        kind,
    }
}

fn append_text(target: &mut String, text: &str) {
    if text.is_empty() {
        return;
    }
    if !target.is_empty() {
        target.push('\n');
    }
    target.push_str(text);
}

fn string_field(value: &Value, field: &str) -> Option<String> {
    value
        .get(field)
        .and_then(Value::as_str)
        .map(ToString::to_string)
}

fn truncate_title(text: &str) -> String {
    let mut title = String::new();
    for character in text.chars().take(TITLE_MAX_CHARS) {
        title.push(character);
    }
    if text.chars().count() > TITLE_MAX_CHARS {
        title.push('…');
    }
    title
}

fn default_sessions_root() -> PathBuf {
    std::env::var_os("HOME").map_or_else(
        || PathBuf::from(".pi/agent/sessions"),
        |home| PathBuf::from(home).join(".pi/agent/sessions"),
    )
}

fn pi_import_enabled() -> bool {
    bcode_config::load_config().map_or(true, |config| {
        config.session_import.enabled && config.session_import.pi.enabled
    })
}

fn configured_session_roots() -> Vec<PathBuf> {
    let Ok(config) = bcode_config::load_config() else {
        return vec![default_sessions_root()];
    };
    let pi = config.session_import.pi;
    match pi.path_mode {
        SessionImportPathMode::DefaultsOnly => vec![default_sessions_root()],
        SessionImportPathMode::CustomOnly => pi.paths,
        SessionImportPathMode::DefaultsAndCustom => {
            let mut paths = vec![default_sessions_root()];
            paths.extend(pi.paths);
            paths
        }
    }
}

fn system_time_ms(time: SystemTime) -> Option<u64> {
    time.duration_since(UNIX_EPOCH).ok().map(|duration| {
        duration
            .as_secs()
            .saturating_mul(1_000)
            .saturating_add(u64::from(duration.subsec_millis()))
    })
}

fn parse_iso_timestamp_ms(timestamp: &str) -> Option<u64> {
    // Fast, dependency-free parser for Pi timestamps like 2026-05-22T20:57:13.970Z.
    let year = timestamp.get(0..4)?.parse::<i32>().ok()?;
    let month = timestamp.get(5..7)?.parse::<u32>().ok()?;
    let day = timestamp.get(8..10)?.parse::<u32>().ok()?;
    let hour = timestamp.get(11..13)?.parse::<u32>().ok()?;
    let minute = timestamp.get(14..16)?.parse::<u32>().ok()?;
    let second = timestamp.get(17..19)?.parse::<u32>().ok()?;
    let millis = timestamp
        .get(20..23)
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(0);
    let days = days_from_civil(year, month, day)?;
    let seconds = days
        .saturating_mul(86_400)
        .saturating_add(i64::from(hour.saturating_mul(3_600)))
        .saturating_add(i64::from(minute.saturating_mul(60)))
        .saturating_add(i64::from(second));
    u64::try_from(seconds).ok().map(|seconds| {
        seconds
            .saturating_mul(1_000)
            .saturating_add(u64::from(millis))
    })
}

fn days_from_civil(year: i32, month: u32, day: u32) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let year = year - i32::from(month <= 2);
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let month = i32::try_from(month).ok()?;
    let day = i32::try_from(day).ok()?;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(i64::from(era * 146_097 + doe - 719_468))
}

bcode_plugin_sdk::declared_plugin!(
    PiSessionImportPlugin,
    manifest = MANIFEST,
    provides = [(
        bcode_session_import::contract::SERVICE_DESCRIPTOR,
        bcode_session_import::bpdl::SERVICE_PACKAGES
    )],
);

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;

    fn fixture_path(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures")
            .join(name)
    }

    #[test]
    fn summary_prefers_session_info_name() {
        let summary =
            read_summary(&fixture_path("pi-session.jsonl")).expect("summary should parse");

        assert_eq!(summary.external_session_id, "pi-session-1");
        assert_eq!(summary.title.as_deref(), Some("Named Pi Session"));
        assert_eq!(
            summary.working_directory.as_deref(),
            Some("/tmp/pi-project")
        );
        assert_eq!(summary.created_at_ms, Some(1_779_483_433_970));
        assert_eq!(summary.message_count, Some(3));
    }

    #[test]
    fn summary_falls_back_to_first_user_message() {
        let summary = read_summary(&fixture_path("pi-session-first-user-title.jsonl"))
            .expect("summary should parse");

        assert_eq!(
            summary.title.as_deref(),
            Some("Fallback title from first user message")
        );
    }

    #[test]
    fn speakers_and_the_model_of_each_reply_are_kept() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("models.jsonl");
        let reply = |model: &str, text: &str| {
            serde_json::json!({"type": "message", "message": {
                "role": "assistant", "provider": "anthropic", "model": model,
                "content": [{"type": "text", "text": text}],
            }})
        };
        let lines = [
            serde_json::json!({"type": "session", "id": "models"}),
            serde_json::json!({"type": "message", "message": {"role": "user", "content": "Hi"}}),
            reply("opus", "one"),
            serde_json::json!({"type": "model_change", "provider": "anthropic", "modelId": "sonnet"}),
            reply("sonnet", "two"),
            reply("opus", "three"),
        ];
        std::fs::write(&path, lines.map(|line| line.to_string()).join("\n")).unwrap();
        let model = |model: &str| ImportableSessionEventKind::ModelChanged {
            provider: "anthropic".to_owned(),
            model: model.to_owned(),
        };
        let assistant = |text: &str| ImportableSessionEventKind::AssistantMessage {
            text: text.to_owned(),
        };
        assert_eq!(
            load_pi_session(&path)
                .unwrap()
                .events
                .into_iter()
                .map(|event| event.kind)
                .collect::<Vec<_>>(),
            [
                ImportableSessionEventKind::UserMessage {
                    text: "Hi".to_owned()
                },
                model("opus"),
                assistant("one"),
                model("sonnet"),
                assistant("two"),
                model("opus"),
                assistant("three"),
            ]
        );
    }

    #[test]
    fn a_prompt_of_only_an_image_is_still_the_users() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("image.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"session","id":"s1","cwd":"/tmp"}"#,
                "\n",
                r#"{"type":"message","id":"m1","message":{"role":"user","content":[{"type":"image","path":"a.png"}]}}"#,
                "\n",
            ),
        )
        .unwrap();

        let session = load_pi_session(&path).unwrap();

        assert!(session.events.iter().any(|event| matches!(
            &event.kind,
            ImportableSessionEventKind::UserMessage { text } if text == IMAGE_MARKER
        )));
        assert!(
            !session.events.iter().any(|event| matches!(
                event.kind,
                ImportableSessionEventKind::SystemMessage { .. }
            ))
        );
    }

    #[test]
    fn load_maps_core_pi_events_and_aggregates_warnings() {
        let session =
            load_pi_session(&fixture_path("pi-session.jsonl")).expect("session should load");

        assert!(
            session
                .events
                .iter()
                .any(|event| matches!(event.kind, ImportableSessionEventKind::UserMessage { .. }))
        );
        assert!(session.events.iter().any(|event| matches!(
            event.kind,
            ImportableSessionEventKind::AssistantReasoningMessage { .. }
        )));
        assert!(session.events.iter().any(|event| matches!(
            event.kind,
            ImportableSessionEventKind::ToolCallRequested { .. }
        )));
        assert!(session.events.iter().any(|event| matches!(
            event.kind,
            ImportableSessionEventKind::ToolCallFinished { .. }
        )));
        assert!(session.events.iter().any(|event| matches!(
            &event.kind,
            ImportableSessionEventKind::UserMessage { text }
                if text.contains("Please fix the thing") && text.contains(IMAGE_MARKER)
        )));
        assert!(
            session
                .events
                .iter()
                .any(|event| matches!(event.kind, ImportableSessionEventKind::AgentChanged { .. }))
        );
        assert!(
            session
                .warnings
                .iter()
                .any(|warning| warning.code == "imported_thinking")
        );
        assert!(
            session
                .warnings
                .iter()
                .any(|warning| warning.code == "images_not_imported")
        );
        assert!(
            session
                .warnings
                .iter()
                .any(|warning| warning.code == "malformed_json")
        );
    }
}
