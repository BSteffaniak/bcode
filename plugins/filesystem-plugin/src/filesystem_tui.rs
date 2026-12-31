//! Native TUI rendering for filesystem request and result visuals.

use crate::file_change_tui::file_change_layout;
use bcode_plugin_models::partial_json::{partial_json_members, partial_json_object_strings};
use bcode_tui_components::source_preview::{SourcePreviewOptions, source_preview_lines};
use bcode_tui_components::source_viewer::{
    SourceViewerInput, SourceViewerStyle, source_viewer_projection,
};
use bcode_tui_components::tool_card::{push_tool_card_detail, tool_card_header};
use bmux_tui::prelude::{Color, Line, Span, Style};
use devicons::{FileIcon, Theme, icon_for_file};
use serde_json::Value;

thread_local! {
    pub(super) static ACTIVE_THEME: std::cell::Cell<Option<crate::filesystem_portable::VisualTheme>> = const {
        std::cell::Cell::new(None)
    };
}

/// Filesystem request/result TUI visual adapter.
#[cfg(feature = "tui")]
#[derive(Default)]
pub struct FilesystemTuiVisualAdapter {
    selection: std::sync::Mutex<Vec<bcode_plugin_sdk::tui::PluginTuiSelectionRow>>,
}

#[cfg(feature = "tui")]
impl bcode_plugin_sdk::tui::PluginTuiVisualAdapter for FilesystemTuiVisualAdapter {
    fn projection(
        &self,
        kind: &str,
        payload: &Value,
        context: &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext,
    ) -> bcode_plugin_sdk::tui::PluginTuiVisualProjection {
        if matches!(
            kind,
            "bcode.filesystem.read" | "bcode.filesystem.artifact.read"
        ) {
            ACTIVE_THEME
                .with(|theme| theme.set(crate::filesystem_portable::VisualContext::theme(context)));
            let (rows, anchors, source_rows) = read_layout(kind, payload, context.width(), context);
            ACTIVE_THEME.with(|theme| theme.set(None));
            let mut source_rows: std::collections::BTreeMap<_, _> = source_rows
                .into_iter()
                .map(|row| ((row.identity.clone(), row.byte_start), row))
                .collect();
            let selection = anchors
                .iter()
                .filter_map(|anchor| {
                    let source = anchor.source.as_ref()?;
                    let row = source_rows.remove(&(source.identity.clone(), source.start))?;
                    Some((anchor.row, row))
                })
                .collect();
            bcode_plugin_sdk::tui::PluginTuiVisualProjection {
                rows,
                anchors,
                selection,
            }
        } else {
            let (rows, anchors) = self.layout(kind, payload, context);
            bcode_plugin_sdk::tui::PluginTuiVisualProjection {
                rows,
                anchors,
                selection: Vec::new(),
            }
        }
    }

    fn selection_row(
        &self,
        identity: &str,
        offset: usize,
    ) -> Option<bcode_plugin_sdk::tui::PluginTuiSelectionRow> {
        self.selection
            .lock()
            .ok()?
            .iter()
            .find(|row| row.identity == identity && row.byte_start == offset)
            .cloned()
    }

    fn tool_presentation(
        &self,
        kind: &str,
        payload: &Value,
        context: &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext,
    ) -> bcode_plugin_sdk::tui::PluginTuiToolPresentation {
        crate::filesystem_summary::filesystem_tool_presentation(kind, payload, &|path| {
            context.display_path(path).to_string()
        })
    }

    fn supports(&self, kind: &str) -> bool {
        matches!(
            kind,
            "bcode.filesystem.request"
                | "bcode.filesystem.read"
                | "bcode.filesystem.image"
                | "bcode.filesystem.exists"
                | "bcode.filesystem.list"
                | "bcode.filesystem.find"
                | "bcode.filesystem.grep"
                | "bcode.filesystem.stat"
                | "bcode.filesystem.artifact.metadata"
                | "bcode.filesystem.artifact.read"
                | "bcode.filesystem.artifact.grep"
                | "bcode.filesystem.request-draft.write"
                | "bcode.filesystem.request-draft.edit"
                | "bcode.filesystem.request-draft.multi-edit"
        )
    }

    fn render_mode(
        &self,
        kind: &str,
        _payload: &Value,
    ) -> bcode_plugin_sdk::tui::PluginTuiVisualRenderMode {
        if matches!(
            kind,
            "bcode.filesystem.request-draft.write"
                | "bcode.filesystem.request-draft.edit"
                | "bcode.filesystem.request-draft.multi-edit"
                | "bcode.filesystem.request"
        ) {
            bcode_plugin_sdk::tui::PluginTuiVisualRenderMode::FullBlock
        } else {
            bcode_plugin_sdk::tui::PluginTuiVisualRenderMode::TranscriptBlock
        }
    }

    fn layout(
        &self,
        kind: &str,
        payload: &Value,
        context: &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext,
    ) -> (
        Vec<Line>,
        Vec<bcode_plugin_sdk::tui_visual::TuiVisualAnchor>,
    ) {
        ACTIVE_THEME
            .with(|theme| theme.set(crate::filesystem_portable::VisualContext::theme(context)));
        let result = match kind {
            "bcode.filesystem.request" => request_layout(payload, context),
            "bcode.filesystem.request-draft.multi-edit" => {
                multi_edit_draft_layout(payload, context)
            }
            "bcode.filesystem.request-draft.write" | "bcode.filesystem.request-draft.edit" => {
                request_draft_layout(kind, payload, context)
            }
            "bcode.filesystem.read" | "bcode.filesystem.artifact.read" => {
                let (rows, anchors, selection) =
                    read_layout(kind, payload, context.width(), context);
                if let Ok(mut retained) = self.selection.lock() {
                    // Replace complete source projections, including offsets that
                    // disappeared during reflow. Other source cards remain cached.
                    let identities: std::collections::BTreeSet<_> =
                        selection.iter().map(|row| row.identity.as_str()).collect();
                    retained.retain(|row| !identities.contains(row.identity.as_str()));
                    retained.extend(selection);
                    // Bounded derived metadata; eviction makes old content unselectable.
                    let excess = retained.len().saturating_sub(4096);
                    retained.drain(..excess);
                }
                (rows, anchors)
            }
            _ => (self.rows(kind, payload, context), Vec::new()),
        };
        ACTIVE_THEME.with(|theme| theme.set(None));
        result
    }

    fn rows(
        &self,
        kind: &str,
        payload: &Value,
        context: &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext,
    ) -> Vec<Line> {
        ACTIVE_THEME
            .with(|theme| theme.set(crate::filesystem_portable::VisualContext::theme(context)));
        let width = context.width();
        let rows = match kind {
            "bcode.filesystem.request-draft.multi-edit" => {
                multi_edit_draft_layout(payload, context).0
            }
            "bcode.filesystem.request" => request_rows(payload, context),
            "bcode.filesystem.request-draft.write" | "bcode.filesystem.request-draft.edit" => {
                request_draft_rows(kind, payload, width, context)
            }
            "bcode.filesystem.read" | "bcode.filesystem.artifact.read" => {
                read_rows(kind, payload, width, context)
            }
            "bcode.filesystem.image" => image_rows(payload, context),
            "bcode.filesystem.exists" => exists_rows(payload, context),
            "bcode.filesystem.list" => list_rows(payload, context),
            "bcode.filesystem.find" => find_rows(payload, context),
            "bcode.filesystem.grep" | "bcode.filesystem.artifact.grep" => {
                grep_rows(payload, width, context)
            }
            "bcode.filesystem.stat" | "bcode.filesystem.artifact.metadata" => {
                metadata_rows(kind, payload, context)
            }
            _ => Vec::new(),
        };
        ACTIVE_THEME.with(|theme| theme.set(None));
        rows
    }
}

// Read only the requested structural level: edit text may itself contain JSON.
pub fn multi_edit_draft_layout(
    payload: &Value,
    context: &impl crate::filesystem_portable::VisualContext,
) -> (
    Vec<Line>,
    Vec<bcode_plugin_models::tui_visual::TuiVisualAnchor>,
) {
    let preview = text(payload, "preview").unwrap_or_default();
    let mut end = preview.len().min(64 * 1024);
    while !preview.is_char_boundary(end) {
        end -= 1;
    }
    let members = partial_json_members(&preview[..end], false);
    let files = members.iter().find(|(key, _)| key == "files");
    let mut rows = card_header("Filesystem multi-edit · assembling…");
    let mut anchors = Vec::new();
    if let Some((_, files)) = files {
        for (file_index, (_, file)) in partial_json_members(files, true)
            .into_iter()
            .take(64)
            .enumerate()
        {
            let fields = partial_json_object_strings(file);
            let path = fields.get("path").map_or("<path pending>", String::as_str);
            let members = partial_json_members(file, false);
            let Some((_, edits)) = members.iter().find(|(key, _)| key == "edits") else {
                push_path_kv(&mut rows, "path", Some(path), context);
                continue;
            };
            for (edit_index, (_, edit)) in partial_json_members(edits, true).into_iter().enumerate()
            {
                if rows.len() >= 1024 {
                    rows.push(Line::from("Additional edits omitted from live preview"));
                    return (rows, anchors);
                }
                let fields = partial_json_object_strings(edit);
                let (edit_rows, edit_anchors) = file_change_layout(
                    &serde_json::json!({
                        "path": path,
                        "old_text": fields.get("old_text"),
                        "new_text": fields.get("new_text"),
                        "title": format!("Proposed edit {} · assembling…", edit_index + 1),
                        "subtitle": "not applied · fragment line numbers pending execution",
                        "argument_bytes": payload.get("argument_bytes"),
                        "truncated": end < preview.len() || payload["truncated"] == true,
                    }),
                    context,
                );
                let offset = rows.len();
                anchors.extend(edit_anchors.into_iter().map(|mut anchor| {
                    anchor.key = format!("draft:{file_index}:{edit_index}:{}", anchor.key);
                    anchor.row += offset;
                    anchor
                }));
                rows.extend(edit_rows);
            }
        }
    }
    (rows, anchors)
}

#[cfg(feature = "tui")]
fn request_draft_rows(
    kind: &str,
    payload: &Value,
    _width: u16,
    context: &impl crate::filesystem_portable::VisualContext,
) -> Vec<Line> {
    request_draft_layout(kind, payload, context).0
}

pub fn request_draft_layout(
    kind: &str,
    payload: &Value,
    context: &impl crate::filesystem_portable::VisualContext,
) -> (
    Vec<Line>,
    Vec<bcode_plugin_models::tui_visual::TuiVisualAnchor>,
) {
    let operation = if kind == "bcode.filesystem.request-draft.edit" {
        "edit"
    } else {
        "write"
    };
    let preview = text(payload, "preview").unwrap_or_default();
    let fields = partial_json_object_strings(preview);
    let path = fields.get("path").cloned();
    let old_text = if operation == "edit" {
        fields.get("old_text").cloned()
    } else {
        Some(String::new())
    };
    let new_text = fields
        .get(if operation == "edit" {
            "new_text"
        } else {
            "contents"
        })
        .cloned();

    let has_content = if operation == "edit" {
        old_text.is_some() || new_text.is_some()
    } else {
        new_text.is_some()
    };
    if has_content {
        let label_path = path.as_deref().unwrap_or("<path pending>");
        let old_text = old_text.as_deref().unwrap_or_default();
        let new_text = new_text.as_deref().unwrap_or_default();
        return file_change_layout(
            &serde_json::json!({
                "path": label_path,
                "old_text": old_text,
                "new_text": new_text,
                "title": format!("Filesystem {operation} · assembling…"),
                "subtitle": if operation == "edit" {
                    match (fields.contains_key("old_text"), fields.contains_key("new_text")) {
                        (true, true) => "line numbers pending execution",
                        (true, false) => "receiving original text · replacement pending",
                        (false, true) => "receiving replacement text · original pending",
                        (false, false) => "receiving edit content",
                    }
                } else if path.is_some() {
                    "new file preview"
                } else {
                    "new file preview · path pending"
                },
                "old_start_line": (operation == "write").then_some(1_u32),
                "new_start_line": (operation == "write").then_some(1_u32),
                "argument_bytes": payload.get("argument_bytes"),
                "truncated": payload.get("truncated"),
            }),
            context,
        );
    }

    let mut rows = card_header(&format!("Filesystem {operation} · assembling…"));
    push_path_kv(&mut rows, "path", path.as_deref(), context);
    push_kv(&mut rows, "received", number(payload, "argument_bytes"));
    push_kv(&mut rows, "truncated", bool_text(payload, "truncated"));
    let state = match (operation, path.is_some()) {
        ("edit", true) => "waiting for original text",
        ("write", true) => "waiting for file content",
        _ => "waiting for file path",
    };
    push_kv(&mut rows, "state", Some(state));
    (rows, Vec::new())
}

#[cfg(feature = "tui")]
fn request_rows(
    payload: &Value,
    context: &impl crate::filesystem_portable::VisualContext,
) -> Vec<Line> {
    request_layout(payload, context).0
}

pub fn request_layout(
    payload: &Value,
    context: &impl crate::filesystem_portable::VisualContext,
) -> (
    Vec<Line>,
    Vec<bcode_plugin_models::tui_visual::TuiVisualAnchor>,
) {
    let arguments = payload.get("arguments").unwrap_or(payload);
    let operation = text(payload, "operation")
        .or_else(|| {
            payload
                .pointer("/_bcode_invocation/tool_name")
                .and_then(Value::as_str)
        })
        .unwrap_or("filesystem tool");
    if operation == "filesystem.write"
        && let (Some(path), Some(contents)) = (text(arguments, "path"), text(arguments, "contents"))
    {
        return file_change_layout(
            &serde_json::json!({
                "path": path,
                "old_text": "",
                "new_text": contents,
                "title": "Filesystem write",
                "subtitle": "new file preview",
                "old_start_line": 1,
                "new_start_line": 1,
            }),
            context,
        );
    }
    if operation == "filesystem.edit"
        && let (Some(path), Some(old_text), Some(new_text)) = (
            text(arguments, "path"),
            text(arguments, "old_text"),
            text(arguments, "new_text"),
        )
    {
        return file_change_layout(
            &serde_json::json!({
                "path": path,
                "old_text": old_text,
                "new_text": new_text,
                "title": "Filesystem edit",
                "subtitle": "line numbers pending execution",
            }),
            context,
        );
    }
    let mut rows = vec![tool_card_header(
        Span::styled("◆ ", accent()),
        Span::styled(operation.to_owned(), title()),
    )];
    push_path_kv(&mut rows, "path", text(arguments, "path"), context);
    push_kv(&mut rows, "pattern", text(arguments, "pattern"));
    push_kv(&mut rows, "patterns", joined(arguments, "patterns"));
    push_kv(&mut rows, "glob", text(arguments, "glob"));
    push_kv(&mut rows, "offset", number(arguments, "offset"));
    push_kv(&mut rows, "limit", number(arguments, "limit"));
    push_kv(&mut rows, "recursive", bool_text(arguments, "recursive"));
    push_kv(
        &mut rows,
        "ignore case",
        bool_text(arguments, "ignore_case"),
    );
    if matches!(operation, "filesystem.grep" | "artifact.grep") {
        push_kv(&mut rows, "mode", text(arguments, "mode"));
        push_kv(&mut rows, "options", search_options(arguments));
        push_kv(&mut rows, "include", joined(arguments, "include"));
        push_kv(&mut rows, "exclude", joined(arguments, "exclude"));
        push_kv(&mut rows, "types", joined(arguments, "types"));
        push_kv(&mut rows, "continues after", text(arguments, "cursor"));
    }
    push_kv(&mut rows, "from end", bool_text(arguments, "from_end"));
    (rows, Vec::new())
}

/// The options of a search that are set, in one line.
fn search_options(arguments: &Value) -> Option<String> {
    let switches = [
        ("regex", "regex"),
        ("smart_case", "smart case"),
        ("whole_word", "whole word"),
        ("include_hidden", "hidden files"),
        ("include_ignored", "ignored files"),
    ];
    let mut options = switches
        .into_iter()
        .filter(|(key, _)| arguments.get(key).and_then(Value::as_bool) == Some(true))
        .map(|(_, name)| name.to_owned())
        .collect::<Vec<_>>();
    for (key, name) in [
        ("context", "context"),
        ("before_context", "before"),
        ("after_context", "after"),
        ("max_matches_per_file", "per file"),
    ] {
        options.extend(number(arguments, key).map(|lines| format!("{name} {lines}")));
    }
    (!options.is_empty()).then(|| options.join(", "))
}

fn joined(arguments: &Value, key: &str) -> Option<String> {
    let values = arguments.get(key)?.as_array()?;
    let values = values.iter().filter_map(Value::as_str).collect::<Vec<_>>();
    (!values.is_empty()).then(|| values.join(", "))
}

#[cfg(feature = "tui")]
fn read_rows(
    kind: &str,
    payload: &Value,
    width: u16,
    context: &impl crate::filesystem_portable::VisualContext,
) -> Vec<Line> {
    read_layout(kind, payload, width, context).0
}

pub fn read_layout(
    kind: &str,
    payload: &Value,
    width: u16,
    context: &impl crate::filesystem_portable::VisualContext,
) -> (
    Vec<Line>,
    Vec<bcode_plugin_models::tui_visual::TuiVisualAnchor>,
    Vec<bcode_plugin_models::tui_selection::PluginTuiSelectionRow>,
) {
    use std::hash::{Hash, Hasher};
    let mut anchors = Vec::new();
    let mut selection = Vec::new();
    let mut rows = card_header(if kind.contains("artifact") {
        "Artifact bytes"
    } else {
        "File contents"
    });
    push_path_kv(&mut rows, "path", text(payload, "path"), context);
    push_kv(
        &mut rows,
        "lines",
        range_text(payload, "start_line", "end_line", "total_lines"),
    );
    push_kv(&mut rows, "bytes", byte_summary(payload));
    if payload.get("truncated").and_then(Value::as_bool) == Some(true) {
        push_kv(&mut rows, "truncated", Some("yes"));
    }
    if let Some(contents) = text(payload, "contents").or_else(|| text(payload, "preview")) {
        rows.push(Line::raw(""));
        let numbered = !kind.contains("artifact");
        let theme = context.theme();
        let input = SourceViewerInput {
            syntax_palette: theme.map(|theme| syntax_palette(theme.syntax)),
            label: text(payload, "path").unwrap_or_default(),
            contents,
            start_line: payload
                .get("start_line")
                .and_then(Value::as_u64)
                .and_then(|line| usize::try_from(line).ok())
                .unwrap_or(1),
            max_lines: 30,
            truncated_message: "preview truncated",
            line_numbers: numbered,
        };
        let projection = source_viewer_projection(input, width);
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        contents.hash(&mut hasher);
        text(payload, "path").hash(&mut hasher);
        input.start_line.hash(&mut hasher);
        let revision = hasher.finish();
        let identity = format!("filesystem-source:{revision:016x}");
        for (index, row) in projection.rows.iter().enumerate() {
            let source = Line::from_spans(row.spans.clone()).plain_text();
            let start = row.source_offset;
            anchors.push(bcode_plugin_models::tui_visual::TuiVisualAnchor {
                key: format!("{identity}:{start}"),
                row: rows.len() + 1 + index,
                source: Some(bcode_plugin_models::tui_visual::TuiVisualSourceRange {
                    identity: identity.clone(),
                    start,
                    end: start + source.len(),
                }),
            });
            let cells = bmux_tui::selection::plain_text_fragments(
                "filesystem",
                identity.clone(),
                bmux_tui::geometry::Rect::new(
                    projection.source_column(),
                    0,
                    u16::try_from(projection.body_width).unwrap_or(u16::MAX),
                    1,
                ),
                0,
                &source,
                start,
                revision,
            )
            .into_iter()
            .map(
                |fragment| bcode_plugin_models::tui_selection::PluginTuiSelectionCell {
                    column: fragment.area.x,
                    width: fragment.area.width,
                    bytes: fragment.source_range,
                },
            )
            .collect();
            selection.push(bcode_plugin_models::tui_selection::PluginTuiSelectionRow {
                identity: identity.clone(),
                byte_start: start,
                text: source,
                cells,
                revision,
            });
        }
        rows.extend(projection.render_rows(
            input.start_line,
            input.truncated_message,
            theme.map_or_else(SourceViewerStyle::default, |theme| SourceViewerStyle {
                source: theme.source.source,
                border: theme.source.border,
                gutter: theme.source.gutter,
                truncated: theme.source.truncated,
            }),
        ));
    }
    (rows, anchors, selection)
}

pub fn image_rows(
    payload: &Value,
    context: &impl crate::filesystem_portable::VisualContext,
) -> Vec<Line> {
    let mut rows = card_header("Image file");
    push_path_kv(&mut rows, "path", text(payload, "path"), context);
    push_kv(&mut rows, "type", text(payload, "mime_type"));
    push_kv(&mut rows, "dimensions", dimensions(payload));
    push_kv(&mut rows, "size", number(payload, "byte_len"));
    rows
}

pub fn exists_rows(
    payload: &Value,
    context: &impl crate::filesystem_portable::VisualContext,
) -> Vec<Line> {
    let exists = payload
        .get("exists")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut rows = card_header(if exists {
        "Path exists"
    } else {
        "Path missing"
    });
    push_path_kv(&mut rows, "path", text(payload, "path"), context);
    push_kv(
        &mut rows,
        "exists",
        Some(if exists { "yes" } else { "no" }.to_owned()),
    );
    rows
}

pub fn list_rows(
    payload: &Value,
    context: &impl crate::filesystem_portable::VisualContext,
) -> Vec<Line> {
    let entries = payload
        .get("entries")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let mut rows = card_header(&format!("Directory entries ({entries})"));
    push_kv(&mut rows, "backend", text(payload, "backend"));
    push_kv(&mut rows, "visited", number(payload, "visited_entries"));
    push_kv(&mut rows, "partial", bool_text(payload, "partial"));
    if let Some(message) = text(payload, "message") {
        push_kv(&mut rows, "note", Some(message));
    }
    rows.push(Line::raw(""));
    if let Some(values) = payload.get("entries").and_then(Value::as_array) {
        for entry in values.iter().take(25) {
            let kind = text(entry, "kind").unwrap_or("file");
            let path = text(entry, "path").unwrap_or_default();
            let (icon, icon_style) = path_icon(path, Some(kind));
            rows.push(Line::from_spans(vec![
                Span::styled(format!("  {icon} "), icon_style),
                Span::styled(context.display_path(path), path_style()),
                Span::styled(
                    if kind == "file" {
                        String::new()
                    } else {
                        format!("  {kind}")
                    },
                    muted(),
                ),
            ]));
        }
        if values.len() > 25 {
            rows.push(Line::from_spans(vec![Span::styled(
                format!("  … {} more entries", values.len() - 25),
                muted(),
            )]));
        }
    }
    rows
}

pub fn find_rows(
    payload: &Value,
    context: &impl crate::filesystem_portable::VisualContext,
) -> Vec<Line> {
    let paths = payload
        .get("paths")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let mut rows = card_header(&format!("Path matches ({paths})"));
    rows.push(Line::raw(""));
    if let Some(values) = payload.get("paths").and_then(Value::as_array) {
        for path in values.iter().filter_map(Value::as_str).take(30) {
            rows.push(Line::from_spans(vec![
                path_icon_span(path, None, "  "),
                Span::styled(context.display_path(path), path_style()),
            ]));
        }
        if values.len() > 30 {
            rows.push(Line::from_spans(vec![Span::styled(
                format!("  … {} more paths", values.len() - 30),
                muted(),
            )]));
        }
    }
    if text(payload, "backend").is_some()
        || number(payload, "visited_entries").is_some()
        || payload.get("partial").and_then(Value::as_bool) == Some(true)
    {
        rows.push(Line::raw(""));
        push_kv(&mut rows, "backend", text(payload, "backend"));
        push_kv(&mut rows, "visited", number(payload, "visited_entries"));
        if payload.get("partial").and_then(Value::as_bool) == Some(true) {
            push_kv(&mut rows, "partial", Some("yes"));
        }
        if let Some(message) = text(payload, "message") {
            push_kv(&mut rows, "note", Some(message));
        }
    }
    rows
}

/// Matches shown of a search.
const MAX_SHOWN_MATCHES: usize = 25;
/// Lines shown of a search, with those around its matches.
const MAX_SHOWN_MATCH_LINES: usize = 75;
const MAX_SHOWN_MATCH_FILES: usize = 30;

pub fn grep_rows(
    payload: &Value,
    width: u16,
    context: &impl crate::filesystem_portable::VisualContext,
) -> Vec<Line> {
    let list = |key| payload.get(key).and_then(Value::as_array);
    let mut rows = match (list("files"), list("counts")) {
        (Some(files), _) => match_file_rows(
            &format!("Files with matches ({})", files.len()),
            files.iter().map(|file| (file.as_str(), None)),
            context,
        ),
        (None, Some(counts)) => {
            let total = number(payload, "total").unwrap_or_default();
            match_file_rows(
                &format!("Match counts ({total} in {} files)", counts.len()),
                counts
                    .iter()
                    .map(|file| (text(file, "path"), number(file, "count"))),
                context,
            )
        }
        (None, None) => match_rows(
            list("matches").map_or_default(Vec::as_slice),
            width,
            context,
        ),
    };

    let has_status = text(payload, "backend").is_some()
        || payload.get("partial").and_then(Value::as_bool) == Some(true)
        || text(payload, "message").is_some();
    if has_status {
        rows.push(Line::raw(""));
        push_kv(&mut rows, "backend", text(payload, "backend"));
        if payload.get("partial").and_then(Value::as_bool) == Some(true) {
            push_kv(&mut rows, "partial", Some("yes".to_owned()));
        }
        if let Some(message) = text(payload, "message") {
            push_kv(&mut rows, "note", Some(message));
        }
    }
    rows
}

/// The files that a search found, each with the number of its matches if that is known.
fn match_file_rows<'a>(
    title: &str,
    files: impl ExactSizeIterator<Item = (Option<&'a str>, Option<String>)>,
    context: &impl crate::filesystem_portable::VisualContext,
) -> Vec<Line> {
    let mut rows = card_header(title);
    rows.push(Line::raw(""));
    let hidden = files.len().saturating_sub(MAX_SHOWN_MATCH_FILES);
    for (path, count) in files.take(MAX_SHOWN_MATCH_FILES) {
        let path = path.unwrap_or_default();
        let mut spans = vec![
            path_icon_span(path, None, "  "),
            Span::styled(context.display_path(path), path_style()),
        ];
        spans.extend(count.map(|count| Span::styled(format!("  {count}"), muted())));
        rows.push(Line::from_spans(spans));
    }
    if hidden > 0 {
        rows.push(Line::from_spans(vec![Span::styled(
            format!("  … {hidden} more files"),
            muted(),
        )]));
    }
    rows
}

/// A line of a file in the result of a search.
struct MatchLine<'a> {
    number: u64,
    text: &'a str,
    /// Whether the start of the line is left out.
    cut: bool,
    /// Whether it is only near a match.
    is_context: bool,
}

/// The lines of a match, in the order of the file.
fn match_lines(found: &Value) -> Vec<MatchLine<'_>> {
    let side = |key| {
        let lines = found.get(key).and_then(Value::as_array);
        lines
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
    };
    let near = |number, text| MatchLine {
        number,
        text,
        cut: false,
        is_context: true,
    };
    let line_number = found
        .get("line_number")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let before = side("before");
    let first = line_number.saturating_sub(u64::try_from(before.len()).unwrap_or(u64::MAX));
    let mut lines = (first..)
        .zip(before)
        .map(|(number, text)| near(number, text))
        .collect::<Vec<_>>();
    lines.extend(text(found, "line").map(|line| {
        MatchLine {
            number: line_number,
            text: line,
            cut: found
                .pointer("/excerpt/line_offset_bytes")
                .and_then(Value::as_u64)
                .is_some_and(|offset| offset > 0),
            is_context: false,
        }
    }));
    lines.extend(
        (line_number.saturating_add(1)..)
            .zip(side("after"))
            .map(|(number, text)| near(number, text)),
    );
    lines
}

fn match_rows(
    values: &[Value],
    width: u16,
    context: &impl crate::filesystem_portable::VisualContext,
) -> Vec<Line> {
    let mut shown_lines = 0;
    let visible = values
        .iter()
        .take(MAX_SHOWN_MATCHES)
        .map(|value| (value, match_lines(value)))
        .take_while(|(_, lines)| {
            // The first match is shown however many lines it has: a search bounds them.
            let fits = shown_lines == 0 || shown_lines + lines.len() <= MAX_SHOWN_MATCH_LINES;
            shown_lines += lines.len();
            fits
        })
        .collect::<Vec<_>>();
    let line_number_width = visible
        .iter()
        .flat_map(|(_, lines)| lines)
        .map(|line| line.number.to_string().len())
        .max()
        .unwrap_or(1);
    // Only a search with context has gaps worth showing.
    let has_context = visible
        .iter()
        .any(|(_, lines)| lines.iter().any(|line| line.is_context));

    let mut rows = card_header(&format!("Text matches ({})", values.len()));
    rows.push(Line::raw(""));
    let mut previous: Option<(&str, u64)> = None;
    for (value, lines) in &visible {
        let path = text(value, "path").unwrap_or_default();
        let first = lines.first().map_or(0, |line| line.number);
        match previous {
            Some((previous_path, last)) if previous_path == path => {
                if has_context && first > last.saturating_add(1) {
                    rows.push(Line::from_spans(vec![Span::styled(
                        format!("  {:>line_number_width$}", "⋮"),
                        muted(),
                    )]));
                }
            }
            _ => {
                if previous.is_some() {
                    rows.push(Line::raw(""));
                }
                rows.push(Line::from_spans(vec![
                    path_icon_span(path, None, "  "),
                    Span::styled(context.display_path(path), path_style()),
                ]));
            }
        }
        previous = Some((path, lines.last().map_or(0, |line| line.number)));
        for line in lines {
            rows.extend(match_line_rows(
                path,
                line,
                line_number_width,
                width,
                context,
            ));
        }
        if let Some(more) = value
            .get("more_in_file")
            .and_then(Value::as_u64)
            .filter(|more| *more > 0)
        {
            let noun = if more == 1 { "match" } else { "matches" };
            rows.push(Line::from_spans(vec![Span::styled(
                format!("  … {more} more {noun} in this file"),
                muted(),
            )]));
        }
    }
    if values.len() > visible.len() {
        rows.push(Line::from_spans(vec![Span::styled(
            format!("  … {} more matches", values.len() - visible.len()),
            muted(),
        )]));
    }
    rows
}

fn match_line_rows(
    path: &str,
    line: &MatchLine<'_>,
    line_number_width: usize,
    width: u16,
    context: &impl crate::filesystem_portable::VisualContext,
) -> Vec<Line> {
    let border = if line.is_context { '┆' } else { '│' };
    let cut = if line.cut { "…" } else { "" };
    let prefix = format!("  {:>line_number_width$} {border} {cut}", line.number);
    let theme = context.theme();
    let mut options = SourcePreviewOptions::new(path, width)
        .max_lines(1)
        .line_prefix(
            &prefix,
            theme.map_or_else(muted, |theme| theme.source.gutter),
        )
        .source_style(theme.map_or_else(Style::new, |theme| theme.source.source))
        .truncated_message(
            "    … preview truncated",
            theme.map_or_else(muted, |theme| theme.source.truncated),
        );
    if let Some(theme) = theme {
        options = options.syntax_palette(syntax_palette(theme.syntax));
    }
    preview_lines_with_options(line.text, &options)
}

pub fn metadata_rows(
    kind: &str,
    payload: &Value,
    context: &impl crate::filesystem_portable::VisualContext,
) -> Vec<Line> {
    let mut rows = card_header(if kind.contains("artifact") {
        "Artifact metadata"
    } else {
        "Path metadata"
    });
    push_path_kv_with_kind(
        &mut rows,
        "path",
        text(payload, "path"),
        text(payload, "kind"),
        context,
    );
    push_kv(&mut rows, "kind", text(payload, "kind"));
    push_kv(&mut rows, "exists", bool_text(payload, "exists"));
    push_kv(&mut rows, "bytes", number(payload, "byte_len"));
    push_kv(&mut rows, "content type", text(payload, "content_type"));
    push_kv(&mut rows, "complete", bool_text(payload, "complete"));
    if let Some(message) = text(payload, "message") {
        push_kv(&mut rows, "note", Some(message));
    }
    rows
}

fn card_header(title_text: &str) -> Vec<Line> {
    vec![tool_card_header(
        Span::styled("◆ ", accent()),
        Span::styled(title_text.to_owned(), title()),
    )]
}

fn preview_lines_with_options(contents: &str, options: &SourcePreviewOptions<'_>) -> Vec<Line> {
    source_preview_lines(contents, options)
}

fn push_path_kv(
    rows: &mut Vec<Line>,
    key: &str,
    path: Option<&str>,
    context: &impl crate::filesystem_portable::VisualContext,
) {
    push_path_kv_with_kind(rows, key, path, None, context);
}

fn push_path_kv_with_kind(
    rows: &mut Vec<Line>,
    key: &str,
    path: Option<&str>,
    kind: Option<&str>,
    context: &impl crate::filesystem_portable::VisualContext,
) {
    if let Some(path) = path.filter(|path| !path.is_empty()) {
        rows.push(Line::from_spans(vec![
            Span::styled(format!("  {key}: "), label()),
            path_icon_span(path, kind, ""),
            Span::styled(context.display_path(path), value_style()),
        ]));
    }
}

fn path_icon_span(path: &str, kind: Option<&str>, prefix: &str) -> Span {
    let (icon, style) = path_icon(path, kind);
    Span::styled(format!("{prefix}{icon} "), style)
}

fn path_icon(path: &str, kind: Option<&str>) -> (char, Style) {
    if kind == Some("directory") {
        return ('\u{f115}', accent());
    }
    if kind == Some("symlink") {
        return ('\u{f481}', accent());
    }

    let icon = icon_for_file(path, &Some(Theme::Dark));
    (icon.icon, file_icon_style(icon))
}

fn file_icon_style(icon: FileIcon) -> Style {
    hex_color(icon.color).map_or_else(accent, |color| Style::new().fg(color))
}

fn hex_color(value: &str) -> Option<Color> {
    let value = value.strip_prefix('#')?;
    if value.len() != 6 {
        return None;
    }
    let red = u8::from_str_radix(&value[0..2], 16).ok()?;
    let green = u8::from_str_radix(&value[2..4], 16).ok()?;
    let blue = u8::from_str_radix(&value[4..6], 16).ok()?;
    Some(Color::Rgb(red, green, blue))
}

fn push_kv<T>(rows: &mut Vec<Line>, key: &str, value: Option<T>)
where
    T: Into<String>,
{
    if let Some(value) = value.map(Into::into) {
        push_tool_card_detail(rows, key, Some(&value), label(), value_style());
    }
}

fn text<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

fn number(payload: &Value, key: &str) -> Option<String> {
    payload
        .get(key)
        .and_then(Value::as_u64)
        .map(|value| value.to_string())
}

fn bool_text(payload: &Value, key: &str) -> Option<String> {
    payload
        .get(key)
        .and_then(Value::as_bool)
        .map(|value| if value { "yes" } else { "no" }.to_owned())
}

fn range_text(payload: &Value, start: &str, end: &str, total: &str) -> Option<String> {
    let start = payload.get(start).and_then(Value::as_u64)?;
    let end = payload.get(end).and_then(Value::as_u64)?;
    let total = payload.get(total).and_then(Value::as_u64)?;
    Some(format!("{start}-{end} of {total}"))
}

fn byte_summary(payload: &Value) -> Option<String> {
    if let Some(total) = payload.get("total_bytes").and_then(Value::as_u64) {
        let returned = payload.get("returned_bytes").and_then(Value::as_u64);
        return Some(returned.map_or_else(
            || total.to_string(),
            |returned| format!("{returned} of {total}"),
        ));
    }
    number(payload, "byte_len")
}

fn dimensions(payload: &Value) -> Option<String> {
    let width = payload.get("width").and_then(Value::as_u64)?;
    let height = payload.get("height").and_then(Value::as_u64)?;
    Some(format!("{width}×{height}"))
}

const fn syntax_palette(
    theme: bcode_syntax_render::SyntaxPalette,
) -> bcode_syntax_render::SyntaxPalette {
    theme
}

fn theme_style(
    select: impl FnOnce(crate::filesystem_portable::VisualTheme) -> Style,
    fallback: Style,
) -> Style {
    ACTIVE_THEME.with(|theme| theme.get().map_or(fallback, select))
}

fn accent() -> Style {
    theme_style(|theme| theme.focused, Style::new().fg(Color::Cyan))
}

fn title() -> Style {
    theme_style(|theme| theme.text, Style::new().fg(Color::White))
}

fn label() -> Style {
    theme_style(|theme| theme.muted, Style::new().fg(Color::BrightBlack))
}

fn value_style() -> Style {
    theme_style(|theme| theme.text, Style::new().fg(Color::White))
}

fn path_style() -> Style {
    theme_style(|theme| theme.focused, Style::new().fg(Color::Blue))
}

fn muted() -> Style {
    theme_style(|theme| theme.muted, Style::new().fg(Color::BrightBlack))
}

#[cfg(all(test, feature = "tui"))]
mod tests {
    #[test]
    fn draft_layout_emits_source_lines_not_border_guesses() {
        use bcode_plugin_sdk::tui::{
            PluginTuiDiffLayout, PluginTuiVisualAdapter, PluginTuiVisualRenderContext,
        };
        let context = PluginTuiVisualRenderContext::new(80, PluginTuiDiffLayout::SideBySide, None);
        let payload = serde_json::json!({"preview": "{\"path\":\"test.rs\",\"old_text\":\"old alpha\\nold beta\",\"new_text\":\"new alpha\\nnew beta\"}", "argument_bytes": 90});
        let (rows, anchors) = FilesystemTuiVisualAdapter::default().layout(
            "bcode.filesystem.request-draft.edit",
            &payload,
            &context,
        );
        assert_eq!(anchors.len(), 4);
        for anchor in anchors {
            let text = rows[anchor.row]
                .spans
                .iter()
                .map(|span| span.content.as_str())
                .collect::<String>();
            assert!(text.contains(if anchor.key.ends_with(":0") {
                "alpha"
            } else {
                "beta"
            }));
        }
    }
    use super::*;
    use std::path::Path;

    const fn terminal_native_syntax_theme() -> bcode_plugin_sdk::tui::PluginTuiTheme {
        use bcode_plugin_sdk::tui::{
            PluginTuiDiffTheme, PluginTuiSourceTheme, PluginTuiSyntaxColor, PluginTuiSyntaxTheme,
            PluginTuiTheme,
        };

        let style = Style::new();
        PluginTuiTheme {
            component_theme_version: bcode_plugin_sdk::tui::PLUGIN_TUI_COMPONENT_THEME_VERSION,
            terminal: None,
            canvas: style,
            text: style,
            muted: style.fg(Color::BrightBlack),
            border: style.fg(Color::BrightBlack),
            focused: style.fg(Color::Cyan),
            selection: style,
            source: PluginTuiSourceTheme {
                // Resolved themes always supply a concrete source foreground, so the
                // fixture must too; a bare style would hide token-vs-base precedence.
                source: style.fg(Color::Default),
                border: style.fg(Color::BrightBlack),
                gutter: style.fg(Color::BrightBlack),
                truncated: style.fg(Color::BrightBlack),
            },
            diff: PluginTuiDiffTheme {
                text: style,
                muted: style,
                title: style,
                label: style,
                added: style,
                removed: style,
                hunk: style,
                added_row: style,
                removed_row: style,
                added_emphasis: style,
                removed_emphasis: style,
            },
            syntax: PluginTuiSyntaxTheme {
                text: PluginTuiSyntaxColor::from_tui(Color::Default),
                comment: PluginTuiSyntaxColor::from_tui(Color::BrightBlack),
                keyword: PluginTuiSyntaxColor::from_tui(Color::Blue),
                function: PluginTuiSyntaxColor::from_tui(Color::Cyan),
                variable: PluginTuiSyntaxColor::from_tui(Color::BrightCyan),
                string: PluginTuiSyntaxColor::from_tui(Color::Green),
                number: PluginTuiSyntaxColor::from_tui(Color::Yellow),
                type_name: PluginTuiSyntaxColor::from_tui(Color::Cyan),
                operator: PluginTuiSyntaxColor::from_tui(Color::Default),
                punctuation: PluginTuiSyntaxColor::from_tui(Color::Default),
                heading: PluginTuiSyntaxColor::from_tui(Color::Magenta),
                link: PluginTuiSyntaxColor::from_tui(Color::BrightBlue),
                raw: PluginTuiSyntaxColor::from_tui(Color::BrightGreen),
                constant: None,
                parameter: None,
                property: None,
                builtin: None,
                tag: None,
                attribute: None,
            },
            component: bcode_plugin_sdk::tui::ComponentTheme::terminal_default(),
        }
        .with_legacy_component()
    }

    fn line_text(line: &Line) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref() as &str)
            .collect::<String>()
    }

    #[test]
    fn multi_edit_drafts_show_partial_nested_edits_before_execution() {
        use bcode_plugin_sdk::tui::PluginTuiVisualAdapter;
        let adapter = FilesystemTuiVisualAdapter::default();
        let schema = "bcode.filesystem.request-draft.multi-edit";
        assert!(adapter.supports(schema));
        for width in [0, 1, 8, 80, 160] {
            let context = bcode_plugin_sdk::tui::PluginTuiVisualRenderContext::new(
                width,
                bcode_plugin_sdk::tui::PluginTuiDiffLayout::Unified,
                None,
            );
            let preview = r#"{"files":[{"path":"one.rs","edits":[{"old_text":"before","new_text":"after"},{"old_text":"other","new_text":"changed"}]},{"edits":[{"new_text":"世界🙂e\u0301"}],"path":"two.rs"},{"path":"three.rs","edits":[{"old_text":"last","new_text":"arriving"#;
            for end in (0..=preview.len()).filter(|end| preview.is_char_boundary(*end)) {
                let payload =
                    serde_json::json!({"preview": &preview[..end], "argument_bytes": end});
                let (rows, anchors) = adapter.layout(schema, &payload, &context);
                assert!(anchors.iter().all(|anchor| anchor.row < rows.len()));
                if width == 80 && end == preview.len() {
                    let rendered = rows.iter().map(line_text).collect::<Vec<_>>().join("\n");
                    for expected in [
                        "one.rs",
                        "two.rs",
                        "three.rs",
                        "after",
                        "changed",
                        "世界",
                        "arriving",
                        "not applied",
                    ] {
                        assert!(
                            rendered.contains(expected),
                            "missing {expected}: {rendered}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn request_draft_adapter_handles_incomplete_invalid_and_truncated_json() {
        let context = bcode_plugin_sdk::tui::PluginTuiVisualRenderContext::new(
            80,
            bcode_plugin_sdk::tui::PluginTuiDiffLayout::Auto { breakpoint: 120 },
            None,
        );
        for (schema, preview, truncated, expected) in [
            (
                "bcode.filesystem.request-draft.write",
                r#"{"path":"src/lib.rs","contents":"hello\nworld"#,
                false,
                "world",
            ),
            (
                "bcode.filesystem.request-draft.edit",
                r#"{"path":"src/lib.rs","old_text":"before\n","new_text":"after"#,
                false,
                "after",
            ),
            (
                "bcode.filesystem.request-draft.edit",
                r#"{"path":"src/lib.rs","old_text":"before","new_text":""}"#,
                false,
                "before",
            ),
            (
                "bcode.filesystem.request-draft.write",
                "not-json-at-all",
                true,
                "waiting for file path",
            ),
        ] {
            let payload = serde_json::json!({
                "preview": preview,
                "argument_bytes": preview.len(),
                "truncated": truncated,
            });
            let rendered = request_draft_rows(schema, &payload, 80, &context)
                .iter()
                .map(line_text)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(rendered.contains("assembling"), "{rendered}");
            assert!(rendered.contains(expected), "{rendered}");
            if preview.contains("contents") || preview.contains("new_text") {
                assert!(rendered.contains("live preview"), "{rendered}");
                assert!(!rendered.contains(r#"{\"path\""#), "{rendered}");
            }
            if truncated {
                assert!(rendered.contains("yes"), "{rendered}");
            }
        }
    }

    #[test]
    fn request_draft_renders_each_field_without_prerequisites_or_false_key_matches() {
        let context = bcode_plugin_sdk::tui::PluginTuiVisualRenderContext::new(
            80,
            bcode_plugin_sdk::tui::PluginTuiDiffLayout::Unified,
            None,
        );
        for (schema, preview, expected, state, forbidden) in [
            (
                "bcode.filesystem.request-draft.edit",
                r#"{"new_text":"replacement first"#,
                "replacement first",
                "original pending",
                None,
            ),
            (
                "bcode.filesystem.request-draft.edit",
                r#"{"old_text":"original first"#,
                "original first",
                "replacement pending",
                None,
            ),
            (
                "bcode.filesystem.request-draft.write",
                r#"{"contents":"body before path"#,
                "body before path",
                "path pending",
                None,
            ),
            (
                "bcode.filesystem.request-draft.edit",
                r#"{"new_text":"contains \\"old_text\\": fake"#,
                "contains",
                "original pending",
                Some("replacement pending"),
            ),
        ] {
            let payload = serde_json::json!({
                "preview": preview,
                "argument_bytes": preview.len(),
                "truncated": false,
            });
            let rendered = request_draft_rows(schema, &payload, 80, &context)
                .iter()
                .map(line_text)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(rendered.contains(expected), "{rendered}");
            assert!(rendered.contains(state), "{rendered}");
            if let Some(forbidden) = forbidden {
                assert!(!rendered.contains(forbidden), "{rendered}");
            }
            assert!(!rendered.contains("waiting for file content"), "{rendered}");
        }
    }

    #[test]
    fn progressive_edit_draft_renders_old_text_before_new_text_starts() {
        let context = bcode_plugin_sdk::tui::PluginTuiVisualRenderContext::new(
            80,
            bcode_plugin_sdk::tui::PluginTuiDiffLayout::Unified,
            None,
        );
        for (preview, expected) in [
            (r#"{"path":"src/lib.rs","old_text":"before"#, "before"),
            (r#"{"path":"src/lib.rs","old_text":"before\nafter"#, "after"),
        ] {
            let payload = serde_json::json!({
                "preview": preview,
                "argument_bytes": preview.len(),
                "truncated": false,
            });
            let rendered = request_draft_rows(
                "bcode.filesystem.request-draft.edit",
                &payload,
                80,
                &context,
            )
            .iter()
            .map(line_text)
            .collect::<Vec<_>>()
            .join("\n");
            assert!(rendered.contains("replacement pending"), "{rendered}");
            assert!(rendered.contains(expected), "{rendered}");
            assert!(!rendered.contains("waiting for file content"), "{rendered}");
        }
    }

    #[test]
    fn progressive_write_and_edit_drafts_render_current_diff_content() {
        let context = bcode_plugin_sdk::tui::PluginTuiVisualRenderContext::new(
            80,
            bcode_plugin_sdk::tui::PluginTuiDiffLayout::Unified,
            None,
        );
        for (schema, previews, expected_each) in [
            (
                "bcode.filesystem.request-draft.write",
                vec![
                    r#"{"path":"src/new.rs","contents":"fn one() {}"#,
                    r#"{"path":"src/new.rs","contents":"fn one() {}\nfn two() {}"#,
                ],
                vec!["fn one() {}", "fn two() {}"],
            ),
            (
                "bcode.filesystem.request-draft.edit",
                vec![
                    r#"{"path":"src/lib.rs","old_text":"old line","new_text":"new"#,
                    r#"{"path":"src/lib.rs","old_text":"old line","new_text":"new line"#,
                ],
                vec!["new", "new line"],
            ),
        ] {
            for (index, preview) in previews.iter().enumerate() {
                let payload = serde_json::json!({
                    "preview": preview,
                    "argument_bytes": preview.len(),
                    "truncated": false,
                });
                let rendered = request_draft_rows(schema, &payload, 80, &context)
                    .iter()
                    .map(line_text)
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(rendered.contains("assembling"), "{rendered}");
                assert!(rendered.contains(expected_each[index]), "{rendered}");
                if index > 0 {
                    assert!(rendered.contains(expected_each[0]), "{rendered}");
                }
            }
        }
    }

    #[test]
    fn request_draft_adapter_bounds_huge_string_rendering() {
        let huge_line = "x".repeat(256 * 1024);
        let preview = format!(r#"{{"path":"src/lib.rs","contents":"{huge_line}"}}"#);
        let payload = serde_json::json!({
            "preview": preview,
            "argument_bytes": preview.len(),
            "truncated": true,
        });
        let rows = request_draft_rows(
            "bcode.filesystem.request-draft.write",
            &payload,
            80,
            &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext::new(
                80,
                bcode_plugin_sdk::tui::PluginTuiDiffLayout::Auto { breakpoint: 120 },
                None,
            ),
        );
        assert!(
            rows.len() <= 25,
            "unexpected unbounded rows: {}",
            rows.len()
        );
        let rendered_bytes = rows
            .iter()
            .map(line_text)
            .map(|line| line.len())
            .sum::<usize>();
        assert!(
            rendered_bytes < 16 * 1024,
            "rendered {rendered_bytes} bytes"
        );
        assert!(
            rows.iter().all(|row| line_text(row).len() < 8 * 1024),
            "one long source line escaped the per-row bound"
        );
    }

    #[test]
    fn owned_source_projection_survives_same_source_reflow_without_cache_lookup() {
        use bcode_plugin_sdk::tui::{
            PluginTuiDiffLayout, PluginTuiVisualAdapter, PluginTuiVisualRenderContext,
        };
        let adapter = FilesystemTuiVisualAdapter::default();
        let payload = serde_json::json!({"path":"test.rs", "contents":"a界e\u{301}long source text\r\nsecond", "start_line":9});
        let narrow = adapter.projection(
            "bcode.filesystem.read",
            &payload,
            &PluginTuiVisualRenderContext::new(24, PluginTuiDiffLayout::Unified, None),
        );
        let wide = adapter.projection(
            "bcode.filesystem.read",
            &payload,
            &PluginTuiVisualRenderContext::new(60, PluginTuiDiffLayout::Unified, None),
        );
        assert_ne!(
            narrow.selection,
            [] as [(
                usize,
                bcode_plugin_models::tui_selection::PluginTuiSelectionRow
            ); 0]
        );
        assert_ne!(narrow.selection, wide.selection);
        assert!(adapter.selection.lock().unwrap().is_empty());
        for projection in [narrow, wide] {
            for (index, source) in projection.selection {
                assert!(projection.rows[index].plain_text().contains(&source.text));
                assert!(projection.anchors.iter().any(|anchor| {
                    anchor.row == index
                        && anchor.source.as_ref().is_some_and(|range| {
                            (range.identity.as_str(), range.start)
                                == (source.identity.as_str(), source.byte_start)
                        })
                }));
            }
        }
    }

    #[test]
    fn source_selection_tracks_projection_across_resize_and_revision() {
        use bcode_plugin_sdk::tui::PluginTuiVisualAdapter;
        let adapter = FilesystemTuiVisualAdapter::default();
        let payload = serde_json::json!({"path":"test.rs", "contents":"a界e\u{301}long source text\r\nsecond", "start_line":9});
        let context = bcode_plugin_sdk::tui::PluginTuiVisualRenderContext::new(
            24,
            bcode_plugin_sdk::tui::PluginTuiDiffLayout::Unified,
            None,
        );
        let (paint, anchors) = adapter.layout("bcode.filesystem.read", &payload, &context);
        assert_ne!(
            anchors,
            [] as [bcode_plugin_models::tui_visual::TuiVisualAnchor; 0]
        );
        for anchor in &anchors {
            let range = anchor.source.as_ref().unwrap();
            let row = adapter.selection_row(&range.identity, range.start).unwrap();
            assert!(paint[anchor.row].plain_text().contains(&row.text));
            assert!(
                row.cells
                    .iter()
                    .all(|cell| row.text.is_char_boundary(cell.bytes.start - row.byte_start))
            );
        }
        let wider = bcode_plugin_sdk::tui::PluginTuiVisualRenderContext::new(
            60,
            bcode_plugin_sdk::tui::PluginTuiDiffLayout::Unified,
            None,
        );
        let (_, wide) = adapter.layout("bcode.filesystem.read", &payload, &wider);
        let obsolete: Vec<_> = anchors
            .iter()
            .filter_map(|anchor| anchor.source.as_ref())
            .filter(|range| {
                !wide.iter().any(|anchor| {
                    anchor.source.as_ref().is_some_and(|current| {
                        current.identity == range.identity && current.start == range.start
                    })
                })
            })
            .collect();
        assert!(
            !obsolete.is_empty(),
            "resize must remove wrapped row starts"
        );
        for range in obsolete {
            assert!(
                adapter
                    .selection_row(&range.identity, range.start)
                    .is_none()
            );
        }
        for range in wide.iter().filter_map(|anchor| anchor.source.as_ref()) {
            assert!(
                adapter
                    .selection_row(&range.identity, range.start)
                    .is_some()
            );
        }
        assert_eq!(
            anchors[0].source.as_ref().unwrap().identity,
            wide[0].source.as_ref().unwrap().identity
        );
        let mut changed = payload;
        changed["contents"] = serde_json::json!("replacement");
        let (_, changed) = adapter.layout("bcode.filesystem.read", &changed, &context);
        assert_ne!(
            anchors[0].source.as_ref().unwrap().identity,
            changed[0].source.as_ref().unwrap().identity
        );
    }

    #[test]
    fn renders_file_type_icons_for_path_results() {
        let rust_icon = icon_for_file("src/lib.rs", &Some(Theme::Dark));
        let payload = serde_json::json!({
            "paths": ["src/lib.rs", "notes.unknown-extension"],
            "backend": "rust",
            "partial": false
        });
        let rows = bcode_plugin_sdk::tui::PluginTuiVisualAdapter::rows(
            &FilesystemTuiVisualAdapter::default(),
            "bcode.filesystem.find",
            &payload,
            &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext::new(
                80,
                bcode_plugin_sdk::tui::PluginTuiDiffLayout::Auto { breakpoint: 120 },
                None,
            ),
        );

        assert!(
            rows.iter().any(|line| line
                .spans
                .iter()
                .any(|span| span.content.contains(rust_icon.icon))),
            "expected Rust icon: {rows:?}"
        );
        assert!(
            rows.iter()
                .any(|line| line.spans.iter().any(|span| span.content.contains('*'))),
            "expected generic unknown-file icon: {rows:?}"
        );
    }

    #[test]
    fn preserves_directory_and_symlink_icons_in_lists() {
        let payload = serde_json::json!({
            "entries": [
                {"path": "src", "kind": "directory"},
                {"path": "current.rs", "kind": "symlink"},
                {"path": "src/lib.rs", "kind": "file"}
            ],
            "backend": "rust",
            "partial": false
        });
        let rows = bcode_plugin_sdk::tui::PluginTuiVisualAdapter::rows(
            &FilesystemTuiVisualAdapter::default(),
            "bcode.filesystem.list",
            &payload,
            &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext::new(
                80,
                bcode_plugin_sdk::tui::PluginTuiDiffLayout::Auto { breakpoint: 120 },
                None,
            ),
        );
        let rendered = rows.iter().map(line_text).collect::<Vec<_>>().join("\n");

        assert!(rendered.contains('\u{f115}'), "{rendered}");
        assert!(rendered.contains('\u{f481}'), "{rendered}");
        assert!(
            rendered.contains(icon_for_file("src/lib.rs", &Some(Theme::Dark)).icon),
            "{rendered}"
        );
    }

    #[test]
    fn renders_path_icons_for_exists_and_stat_results() {
        let icon = icon_for_file("src/lib.rs", &Some(Theme::Dark)).icon;
        for (kind, payload) in [
            (
                "bcode.filesystem.exists",
                serde_json::json!({"path": "src/lib.rs", "exists": true}),
            ),
            (
                "bcode.filesystem.stat",
                serde_json::json!({
                    "path": "src/lib.rs",
                    "kind": "file",
                    "exists": true
                }),
            ),
        ] {
            let rows = bcode_plugin_sdk::tui::PluginTuiVisualAdapter::rows(
                &FilesystemTuiVisualAdapter::default(),
                kind,
                &payload,
                &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext::new(
                    80,
                    bcode_plugin_sdk::tui::PluginTuiDiffLayout::Auto { breakpoint: 120 },
                    None,
                ),
            );
            let rendered = rows.iter().map(line_text).collect::<Vec<_>>().join("\n");
            assert!(rendered.contains(icon), "{kind}: {rendered}");
        }
    }

    #[test]
    fn adapter_uses_host_theme_for_tool_card_roles() {
        let mut theme = terminal_native_syntax_theme();
        theme.focused = Style::new().fg(Color::Magenta);
        theme.text = Style::new().fg(Color::Green);
        theme.muted = Style::new().fg(Color::Yellow);
        let theme = theme.with_legacy_component();
        let context = bcode_plugin_sdk::tui::PluginTuiVisualRenderContext::new(
            80,
            bcode_plugin_sdk::tui::PluginTuiDiffLayout::Auto { breakpoint: 120 },
            None,
        )
        .with_theme(theme);
        let rows = bcode_plugin_sdk::tui::PluginTuiVisualAdapter::rows(
            &FilesystemTuiVisualAdapter::default(),
            "bcode.filesystem.exists",
            &serde_json::json!({"path": "src/lib.rs", "exists": true}),
            &context,
        );

        assert_eq!(rows[0].spans[0].style.fg, Some(Color::Magenta));
        assert!(rows.iter().flat_map(|line| &line.spans).any(|span| {
            span.content.contains("exists") && span.style.fg == Some(Color::Yellow)
        }));
        assert!(
            rows.iter().flat_map(|line| &line.spans).any(|span| {
                span.content.contains("yes") && span.style.fg == Some(Color::Green)
            })
        );
    }

    #[test]
    fn renders_grep_matches() {
        let payload = serde_json::json!({
            "matches": [{"path": "src/lib.rs", "line_number": 7, "line": "needle here"}],
            "backend": "rust",
            "partial": false
        });
        let rows = bcode_plugin_sdk::tui::PluginTuiVisualAdapter::rows(
            &FilesystemTuiVisualAdapter::default(),
            "bcode.filesystem.grep",
            &payload,
            &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext::new(
                80,
                bcode_plugin_sdk::tui::PluginTuiDiffLayout::Auto { breakpoint: 120 },
                None,
            ),
        );
        let rendered = rows.iter().map(line_text).collect::<Vec<_>>().join("\n");
        assert!(rendered.contains("Text matches (1)"), "{rendered}");
        assert!(
            rendered.contains(&Path::new("src").join("lib.rs").display().to_string()),
            "{rendered}"
        );
        assert!(rendered.contains("  7 │ needle here"), "{rendered}");
    }

    #[test]
    fn renders_read_contents_with_syntax_spans_and_absolute_line_numbers() {
        let payload = serde_json::json!({
            "path": "src/lib.rs",
            "contents": "pub fn main() {}\nlet value = 1;",
            "start_line": 9,
            "truncated": false
        });
        let context = bcode_plugin_sdk::tui::PluginTuiVisualRenderContext::new(
            80,
            bcode_plugin_sdk::tui::PluginTuiDiffLayout::Auto { breakpoint: 120 },
            None,
        )
        .with_theme(terminal_native_syntax_theme());
        let rows = bcode_plugin_sdk::tui::PluginTuiVisualAdapter::rows(
            &FilesystemTuiVisualAdapter::default(),
            "bcode.filesystem.read",
            &payload,
            &context,
        );
        let rendered = rows.iter().map(line_text).collect::<Vec<_>>().join("\n");
        assert!(rendered.contains("9 │ pub fn main() {}"), "{rendered}");
        assert!(rendered.contains("10 │ let value = 1;"), "{rendered}");

        assert!(
            rows.iter()
                .flat_map(|line| line.spans.iter())
                .any(|span| span.style.fg == Some(Color::Blue)),
            "expected themed Rust keyword spans: {rows:?}"
        );
        assert!(
            rows.iter()
                .flat_map(|line| line.spans.iter())
                .any(|span| span.style.fg == Some(Color::Yellow)),
            "expected themed Rust number spans: {rows:?}"
        );
        assert!(
            [Color::Blue, Color::Cyan, Color::BrightCyan, Color::Yellow]
                .into_iter()
                .filter(|color| rows
                    .iter()
                    .flat_map(|line| line.spans.iter())
                    .any(|span| span.style.fg == Some(*color)))
                .count()
                >= 3,
            "expected multiple syntax colors in themed file contents: {rows:?}"
        );
    }

    #[test]
    fn renders_markdown_contents_with_distinct_markup_colors() {
        let payload = serde_json::json!({
            "path": "README.md",
            "contents": "# Heading\n\ntext `code` [link](https://example.com)",
            "start_line": 1,
            "truncated": false
        });
        let context = bcode_plugin_sdk::tui::PluginTuiVisualRenderContext::new(
            80,
            bcode_plugin_sdk::tui::PluginTuiDiffLayout::Auto { breakpoint: 120 },
            None,
        )
        .with_theme(terminal_native_syntax_theme());
        let rows = bcode_plugin_sdk::tui::PluginTuiVisualAdapter::rows(
            &FilesystemTuiVisualAdapter::default(),
            "bcode.filesystem.read",
            &payload,
            &context,
        );

        for (color, description) in [
            (Color::Magenta, "heading"),
            (Color::BrightBlue, "link"),
            (Color::BrightGreen, "inline code"),
        ] {
            assert!(
                rows.iter()
                    .flat_map(|line| line.spans.iter())
                    .any(|span| span.style.fg == Some(color)),
                "expected themed markdown {description} spans: {rows:?}"
            );
        }
    }

    #[test]
    fn artifact_reads_use_unnumbered_source_cards() {
        let payload = serde_json::json!({
            "path": "trace.txt",
            "contents": "partial bytes",
            "offset_bytes": 12,
            "truncated": true
        });
        let rows = bcode_plugin_sdk::tui::PluginTuiVisualAdapter::rows(
            &FilesystemTuiVisualAdapter::default(),
            "bcode.filesystem.artifact.read",
            &payload,
            &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext::new(
                80,
                bcode_plugin_sdk::tui::PluginTuiDiffLayout::Auto { breakpoint: 120 },
                None,
            ),
        );
        let rendered = rows.iter().map(line_text).collect::<Vec<_>>().join("\n");
        assert!(rendered.contains("partial bytes"), "{rendered}");
        assert!(!rendered.contains("1 │ partial bytes"), "{rendered}");
    }

    #[test]
    fn groups_consecutive_grep_matches_and_aligns_line_numbers() {
        let payload = serde_json::json!({
            "matches": [
                {"path": "src/lib.rs", "line_number": 7, "line": "pub fn first() {}"},
                {"path": "src/lib.rs", "line_number": 123, "line": "pub fn second() {}"},
                {"path": "src/main.rs", "line_number": 9, "line": "fn main() {}"}
            ],
            "backend": "rust",
            "partial": false
        });
        let rows = bcode_plugin_sdk::tui::PluginTuiVisualAdapter::rows(
            &FilesystemTuiVisualAdapter::default(),
            "bcode.filesystem.grep",
            &payload,
            &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext::new(
                80,
                bcode_plugin_sdk::tui::PluginTuiDiffLayout::Auto { breakpoint: 120 },
                None,
            ),
        );
        let rendered = rows.iter().map(line_text).collect::<Vec<_>>().join("\n");

        assert_eq!(
            rendered
                .matches(&Path::new("src").join("lib.rs").display().to_string())
                .count(),
            1,
            "{rendered}"
        );
        assert_eq!(
            rendered
                .matches(&Path::new("src").join("main.rs").display().to_string())
                .count(),
            1,
            "{rendered}"
        );
        assert!(rendered.contains("    7 │ pub fn first() {}"), "{rendered}");
        assert!(
            rendered.contains("  123 │ pub fn second() {}"),
            "{rendered}"
        );
        assert!(rendered.find("backend").unwrap() > rendered.find("fn main").unwrap());
        assert!(!rendered.contains("partial:"), "{rendered}");
    }

    fn grep_card(payload: &Value) -> String {
        let rows = bcode_plugin_sdk::tui::PluginTuiVisualAdapter::rows(
            &FilesystemTuiVisualAdapter::default(),
            "bcode.filesystem.grep",
            payload,
            &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext::new(
                80,
                bcode_plugin_sdk::tui::PluginTuiDiffLayout::Auto { breakpoint: 120 },
                None,
            ),
        );
        rows.iter().map(line_text).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn grep_context_is_numbered_and_gaps_are_marked() {
        let rendered = grep_card(&serde_json::json!({
            "matches": [
                {"path": "a.txt", "line_number": 9, "line": "nine",
                 "before": ["seven", "eight"], "after": ["ten"]},
                {"path": "a.txt", "line_number": 11, "line": "eleven"},
                {"path": "a.txt", "line_number": 20, "line": "twenty", "before": ["nineteen"],
                 "excerpt": {"line_offset_bytes": 5, "line_bytes": 90}}
            ],
            "partial": false
        }));
        let start = rendered.find("   7 ┆ seven").expect("first line");
        assert_eq!(
            rendered[start..]
                .lines()
                .map(str::trim_end)
                .collect::<Vec<_>>(),
            [
                "   7 ┆ seven",
                "   8 ┆ eight",
                "   9 │ nine",
                "  10 ┆ ten",
                "  11 │ eleven",
                "   ⋮",
                "  19 ┆ nineteen",
                "  20 │ …twenty",
            ],
            "{rendered}"
        );
    }

    #[test]
    fn grep_context_keeps_the_card_bounded() {
        let near = vec!["near"; 10];
        let found = serde_json::json!({
            "path": "a.txt", "line_number": 100, "line": "x", "before": near, "after": near
        });
        let rendered = grep_card(&serde_json::json!({ "matches": vec![found; 20] }));
        assert!(rendered.contains("Text matches (20)"), "{rendered}");
        assert!(rendered.contains("… 17 more matches"), "{rendered}");
    }

    #[test]
    fn renders_grep_files_and_counts() {
        let files = grep_card(&serde_json::json!({
            "files": (0..32).map(|index| format!("file-{index}.rs")).collect::<Vec<_>>(),
            "backend": "rg", "partial": true, "message": "not searched: 1 binary (a.bin)"
        }));
        assert!(files.contains("Files with matches (32)"), "{files}");
        assert!(
            files.contains("file-29.rs") && !files.contains("file-30.rs"),
            "{files}"
        );
        assert!(files.contains("… 2 more files"), "{files}");
        assert!(
            files.contains("partial: yes") && files.contains("a.bin"),
            "{files}"
        );
        let counts = grep_card(&serde_json::json!({
            "counts": [{"path": "a.rs", "count": 7}, {"path": "b.rs", "count": 5}], "total": 12
        }));
        assert!(counts.contains("Match counts (12 in 2 files)"), "{counts}");
        assert!(counts.contains("a.rs  7"), "{counts}");
    }

    #[test]
    fn a_search_request_shows_its_mode_and_options() {
        let rows = request_layout(
            &serde_json::json!({
                "operation": "filesystem.grep", "path": "src", "patterns": ["foo", "bar"],
                "regex": true, "whole_word": false, "context": 2, "max_matches_per_file": 3,
                "mode": "count", "include": ["*.rs", "Cargo.toml"], "exclude": ["*.md", "gen"]
            }),
            &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext::new(
                80,
                bcode_plugin_sdk::tui::PluginTuiDiffLayout::Auto { breakpoint: 120 },
                None,
            ),
        )
        .0;
        let rendered = rows.iter().map(line_text).collect::<Vec<_>>().join("\n");
        for expected in [
            "patterns: foo, bar",
            "mode: count",
            "options: regex, context 2, per file 3",
            "include: *.rs, Cargo.toml",
            "exclude: *.md, gen",
        ] {
            assert!(rendered.contains(expected), "{rendered}");
        }

        let capped = grep_card(&serde_json::json!({
            "matches": [{
                "path": "src/lib.rs", "line_number": 7, "line": "needle", "more_in_file": 4
            }],
            "partial": true
        }));
        assert!(capped.contains("… 4 more matches in this file"), "{capped}");
    }

    #[test]
    fn renders_grep_matches_with_syntax_spans() {
        let payload = serde_json::json!({
            "matches": [{"path": "src/lib.rs", "line_number": 7, "line": "pub fn main() {}"}],
            "backend": "rust",
            "partial": false
        });
        let rows = bcode_plugin_sdk::tui::PluginTuiVisualAdapter::rows(
            &FilesystemTuiVisualAdapter::default(),
            "bcode.filesystem.grep",
            &payload,
            &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext::new(
                80,
                bcode_plugin_sdk::tui::PluginTuiDiffLayout::Auto { breakpoint: 120 },
                None,
            ),
        );

        assert!(
            rows.iter()
                .flat_map(|line| line.spans.iter())
                .any(|span| span.content.as_str() == "pub" && span.style.fg.is_some()),
            "expected highlighted Rust grep spans: {rows:?}"
        );
    }

    #[test]
    fn read_preview_limits_rendered_source_lines() {
        let contents = (0..35)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let payload = serde_json::json!({
            "path": "notes.txt",
            "contents": contents,
            "truncated": false
        });
        let rows = bcode_plugin_sdk::tui::PluginTuiVisualAdapter::rows(
            &FilesystemTuiVisualAdapter::default(),
            "bcode.filesystem.read",
            &payload,
            &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext::new(
                80,
                bcode_plugin_sdk::tui::PluginTuiDiffLayout::Auto { breakpoint: 120 },
                None,
            ),
        );
        let rendered = rows.iter().map(line_text).collect::<Vec<_>>().join("\n");

        assert!(rendered.contains("line 29"), "{rendered}");
        assert!(!rendered.contains("line 30"), "{rendered}");
        assert!(rendered.contains("preview truncated"), "{rendered}");
    }
}
