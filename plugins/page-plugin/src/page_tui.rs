//! Native TUI adapter for page artifacts: a one-line header (title, id, version, keys) and
//! the embedded page, which the host lays out and paints with `bmux_html_view`. Pages
//! without renderable HTML show their fallback text in the rows.

use bcode_page_models::{PAGE_ARTIFACT_SCHEMA, PageRef};
use bcode_tui_components::tool_card::{ToolCardStyle, tool_card_header};
use bmux_tui::prelude::{Line, Span};
use serde_json::Value;

/// Page artifact adapter.
pub struct PageTuiVisualAdapter;

fn page(payload: &Value) -> Option<PageRef> {
    serde_json::from_value(payload.clone()).ok()
}

impl bcode_plugin_sdk::tui::PluginTuiVisualAdapter for PageTuiVisualAdapter {
    fn supports(&self, kind: &str) -> bool {
        kind == PAGE_ARTIFACT_SCHEMA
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
        bcode_plugin_sdk::tui::PluginTuiToolPresentation {
            summary: page(payload).map(|page| {
                let version = page
                    .version
                    .map_or_else(String::new, |version| format!(" {version}"));
                format!("{} · {}{version}", page.display_title(), page.page_id)
            }),
            ..bcode_plugin_sdk::tui::PluginTuiToolPresentation::default()
        }
    }

    fn page(&self, _kind: &str, payload: &Value) -> Option<PageRef> {
        page(payload).filter(|page| page.html.is_some())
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
        let Some(page) = page(payload) else {
            return vec![Line::from_spans(vec![Span::styled(
                "page artifact could not be read",
                style.muted,
            )])];
        };
        let version = page
            .version
            .map_or_else(String::new, |version| format!(" {version}"));
        let mut rows = vec![tool_card_header(
            Span::styled("▤ ", style.accent),
            Span::styled(page.display_title().to_owned(), style.title),
        )];
        rows[0].spans.push(Span::styled(
            format!("  {}{version} · o browser · p panel", page.page_id),
            style.muted,
        ));
        if page.html.is_none() {
            rows.extend(
                page.fallback_text
                    .lines()
                    .map(|line| Line::from_spans(vec![Span::styled(line.to_owned(), style.value)])),
            );
        }
        rows
    }
}
