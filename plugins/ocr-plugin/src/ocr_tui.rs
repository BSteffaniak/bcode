//! Native TUI rendering for OCR tool visuals.

use bcode_tui_components::tool_card::{ToolCardStyle, push_tool_card_detail, tool_card_header};
use bmux_tui::prelude::{Line, Span};
use serde_json::Value;

/// OCR TUI visual adapter.
pub struct OcrTuiVisualAdapter;

impl bcode_plugin_sdk::tui::PluginTuiVisualAdapter for OcrTuiVisualAdapter {
    fn supports(&self, kind: &str) -> bool {
        matches!(
            kind,
            "bcode.ocr.request" | "bcode.ocr.extract_result" | "bcode.ocr.status"
        )
    }

    fn render_mode(
        &self,
        _kind: &str,
        _payload: &Value,
    ) -> bcode_plugin_sdk::tui::PluginTuiVisualRenderMode {
        bcode_plugin_sdk::tui::PluginTuiVisualRenderMode::TranscriptBlock
    }

    fn rows(
        &self,
        kind: &str,
        payload: &Value,
        context: &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext,
    ) -> Vec<Line> {
        let width = context.width();
        let style = tool_card_style(context);
        match kind {
            "bcode.ocr.request" => request_rows(payload, context, style),
            "bcode.ocr.extract_result" => extract_rows(payload, width, context, style),
            "bcode.ocr.status" => status_rows(payload, style),
            _ => Vec::new(),
        }
    }
}

fn request_rows(
    payload: &Value,
    context: &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext,
    style: ToolCardStyle,
) -> Vec<Line> {
    let arguments = payload.get("arguments").unwrap_or(payload);
    let mut rows = header("OCR request", style);
    push_kv(&mut rows, "operation", value(arguments, "operation"), style);
    push_kv(
        &mut rows,
        "path",
        text(arguments, "path").map(|path| context.display_path(path).to_string()),
        style,
    );
    for key in [
        "url",
        "language",
        "engine",
        "max_bytes",
        "max_download_bytes",
    ] {
        push_kv(&mut rows, key, value(arguments, key), style);
    }
    rows
}

fn extract_rows(
    payload: &Value,
    width: u16,
    context: &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext,
    style: ToolCardStyle,
) -> Vec<Line> {
    let mut rows = header("OCR text", style);
    push_kv(
        &mut rows,
        "source",
        source_text(payload).map(|source| {
            if payload.get("source").and_then(|v| v.get("path")).is_some() {
                context.display_path(source).to_string()
            } else {
                source
            }
        }),
        style,
    );
    push_kv(&mut rows, "engine", text(payload, "engine"), style);
    push_kv(&mut rows, "language", text(payload, "language"), style);
    push_kv(&mut rows, "bytes", byte_summary(payload), style);
    push_kv(&mut rows, "truncated", value(payload, "truncated"), style);
    if let Some(text) = text(payload, "text") {
        rows.push(Line::raw(""));
        rows.extend(preview_rows(text, width, style));
    }
    rows
}

fn status_rows(payload: &Value, style: ToolCardStyle) -> Vec<Line> {
    let mut rows = header("OCR status", style);
    let Some(extract) = payload.get("extract") else {
        return rows;
    };
    push_kv(&mut rows, "available", value(extract, "available"), style);
    push_kv(
        &mut rows,
        "default engine",
        text(extract, "default_engine"),
        style,
    );
    if let Some(engines) = extract.get("engines").and_then(Value::as_array) {
        rows.push(Line::raw(""));
        for engine in engines {
            rows.push(Line::from_spans(vec![
                Span::styled("  ◆ ", style.accent),
                Span::styled(
                    text(engine, "name").unwrap_or("engine").to_owned(),
                    style.title,
                ),
                Span::styled(
                    format!(
                        "  {}  {}",
                        value(engine, "available").unwrap_or_else(|| "unknown".to_string()),
                        text(engine, "quality").unwrap_or_default()
                    ),
                    style.muted,
                ),
            ]));
            push_kv(&mut rows, "version", text(engine, "version"), style);
        }
    }
    rows
}

fn preview_rows(text: &str, width: u16, style: ToolCardStyle) -> Vec<Line> {
    let max_width = usize::from(width.saturating_sub(4));
    text.lines()
        .take(24)
        .map(|line| {
            Line::from_spans(vec![
                Span::styled(
                    bcode_tui_components::compact::truncate_width("  │ ", usize::from(width)),
                    style.muted,
                ),
                Span::raw(truncate(line, max_width)),
            ])
        })
        .collect()
}

fn source_text(payload: &Value) -> Option<String> {
    let source = payload.get("source")?;
    text(source, "url")
        .or_else(|| text(source, "path"))
        .map(ToOwned::to_owned)
}

fn byte_summary(payload: &Value) -> Option<String> {
    let text_bytes = payload.get("text_bytes").and_then(Value::as_u64)?;
    let full_text_bytes = payload.get("full_text_bytes").and_then(Value::as_u64)?;
    Some(format!("{text_bytes} of {full_text_bytes}"))
}

fn header(title: &str, style: ToolCardStyle) -> Vec<Line> {
    vec![tool_card_header(
        Span::styled("◆ ", style.accent),
        Span::styled(title.to_owned(), style.title),
    )]
}

fn push_kv<T>(rows: &mut Vec<Line>, key: &str, value: Option<T>, style: ToolCardStyle)
where
    T: Into<String>,
{
    if let Some(value) = value.map(Into::into) {
        push_tool_card_detail(rows, key, Some(&value), style.muted, style.value);
    }
}

fn text<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

fn value(payload: &Value, key: &str) -> Option<String> {
    payload.get(key).and_then(|value| {
        value
            .as_str()
            .map(ToOwned::to_owned)
            .or_else(|| {
                value
                    .as_bool()
                    .map(|value| if value { "yes" } else { "no" }.to_string())
            })
            .or_else(|| value.as_u64().map(|value| value.to_string()))
    })
}

fn truncate(value: &str, width: usize) -> String {
    bcode_tui_components::compact::truncate_width(value, width)
}

fn tool_card_style(context: &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext) -> ToolCardStyle {
    ToolCardStyle::from_component_theme(context.theme().and_then(|theme| theme.component_theme()))
}
