//! The transcript card of a `workflow.run` result: the run, its status, its steps, and the
//! steps blocked on a person with where to act on them (`/inbox`).

use bcode_tui_components::tool_card::{ToolCardStyle, tool_card_header_rows};
use bcode_workflow_ui_models::PersonWait;
use bmux_tui::prelude::{Line, Span, Style};
use serde_json::Value;

use crate::tools::RUN_ARTIFACT_SCHEMA;

/// The manifest's visual adapter id.
pub const ADAPTER_ID: &str = "workflow-run-card";

/// Nesting levels a card indents; deeper steps line up with the deepest.
const MAX_INDENT: usize = 4;

/// Renders [`RUN_ARTIFACT_SCHEMA`] artifacts.
#[derive(Debug, Clone, Copy, Default)]
pub struct RunCardAdapter;

/// A step status's glyph and how it is styled.
fn glyph(status: &str, style: &ToolCardStyle) -> (&'static str, Style) {
    match status {
        "completed" => ("✓", style.success),
        "failed" | "faulted" | "orphaned" => ("✗", style.error),
        "aborted" => ("⊘", style.error),
        "running" | "completing" => ("●", style.accent),
        "waiting" | "sleeping" | "pending" => ("◌", style.warning),
        "skipped" => ("–", style.muted),
        _ => ("·", style.muted),
    }
}

fn text<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

/// The card's rows at `width`.
#[must_use]
pub fn rows(payload: &Value, width: u16, style: &ToolCardStyle) -> Vec<Line> {
    let status = text(payload, "status").unwrap_or("unknown");
    let (icon, icon_style) = glyph(status, style);
    let metadata = [
        Some(Span::styled(status.to_owned(), icon_style)),
        text(payload, "run").map(|run| Span::styled(run.to_owned(), style.muted)),
    ]
    .into_iter()
    .flatten();
    let mut rows = tool_card_header_rows(
        Span::styled(format!("{icon} "), icon_style),
        Span::styled(
            format!("Workflow {}", text(payload, "workflow").unwrap_or("run")),
            style.title,
        ),
        metadata,
        width,
        style.muted,
    );
    for step in payload
        .get("steps")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let status = text(step, "status").unwrap_or("planned");
        let (icon, icon_style) = if step.get("waiting_on").is_some() {
            ("⚠", style.warning)
        } else {
            glyph(status, style)
        };
        let depth = step
            .get("depth")
            .and_then(Value::as_u64)
            .map_or(0, |depth| usize::try_from(depth).unwrap_or(MAX_INDENT))
            .min(MAX_INDENT);
        rows.push(Line::from_spans(vec![
            Span::raw("  ".repeat(depth + 1)),
            Span::styled(format!("{icon} "), icon_style),
            Span::styled(
                text(step, "label").unwrap_or_default().to_owned(),
                style.value,
            ),
            Span::styled(
                format!("  {}", text(step, "kind").unwrap_or_default()),
                style.muted,
            ),
        ]));
    }
    if let Some(more) = payload
        .get("more_steps")
        .and_then(Value::as_u64)
        .filter(|more| *more > 0)
    {
        rows.push(Line::from_spans(vec![Span::styled(
            format!("  … {more} more steps"),
            style.muted,
        )]));
    }
    for blocked in payload
        .get("blocked")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let wait = blocked
            .get("waiting_on")
            .cloned()
            .and_then(|wait| serde_json::from_value::<PersonWait>(wait).ok());
        let needs = wait.map_or("waits on a person", PersonWait::needs);
        rows.push(Line::from_spans(vec![
            Span::styled("  ⚠ ", style.warning),
            Span::styled(
                format!("{} {needs}", text(blocked, "step").unwrap_or("a step")),
                style.warning,
            ),
            Span::styled(" · /inbox", style.muted),
        ]));
    }
    if let Some(error) = text(payload, "error") {
        rows.push(Line::from_spans(vec![Span::styled(
            format!("  {error}"),
            style.error,
        )]));
    }
    rows
}

impl bcode_plugin_sdk::tui::PluginTuiVisualAdapter for RunCardAdapter {
    fn supports(&self, kind: &str) -> bool {
        kind == RUN_ARTIFACT_SCHEMA
    }

    fn render_mode(
        &self,
        _kind: &str,
        _payload: &Value,
    ) -> bcode_plugin_sdk::tui::PluginTuiVisualRenderMode {
        bcode_plugin_sdk::tui::PluginTuiVisualRenderMode::TranscriptBlock
    }

    fn tool_presentation(
        &self,
        _kind: &str,
        payload: &Value,
        _context: &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext,
    ) -> bcode_plugin_sdk::tui::PluginTuiToolPresentation {
        let target = text(payload, "workflow").map(str::to_owned);
        let summary = match (&target, text(payload, "status")) {
            (Some(workflow), Some(status)) => Some(format!("{workflow} · {status}")),
            (Some(workflow), None) => Some(workflow.clone()),
            (None, status) => status.map(str::to_owned),
        };
        bcode_plugin_sdk::tui::PluginTuiToolPresentation {
            summary,
            target,
            sections: Vec::new(),
        }
    }

    fn rows(
        &self,
        _kind: &str,
        payload: &Value,
        context: &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext,
    ) -> Vec<Line> {
        let style = ToolCardStyle::from_component_theme(
            context.theme().and_then(|theme| theme.component_theme()),
        );
        rows(payload, context.width(), &style)
    }
}
