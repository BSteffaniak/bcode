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

/// Request-draft schema of `page_create` and `page_update` while their arguments stream.
pub const PAGE_REQUEST_DRAFT_SCHEMA: &str = "bcode.page.request-draft";

/// What a page tool call has written so far.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PageDraft {
    /// The tool (`page_create` or `page_update`).
    pub tool_name: String,
    /// `page_id`, once written.
    pub page_id: Option<String>,
    /// `title`, once written.
    pub title: Option<String>,
    /// The page's HTML so far (a full page, or a patch's replacement element).
    pub html: Option<String>,
    /// The element a patch replaces, for a patch.
    pub element_id: Option<String>,
    /// Argument bytes the model has written.
    pub argument_bytes: u64,
    /// Whether the preview stopped keeping bytes (the arguments are longer than it holds).
    pub truncated: bool,
}

impl PageDraft {
    /// The draft a request-draft payload carries: its partial arguments, decoded as far as
    /// they are complete.
    #[must_use]
    pub fn of(payload: &Value) -> Self {
        // A complete request carries its arguments as the payload itself.
        if payload.get("preview").is_none()
            && let Some(invocation) = payload.get("_bcode_invocation")
        {
            let text = |value: Option<&Value>| value.and_then(Value::as_str).map(str::to_owned);
            let patch = payload.get("patch");
            return Self {
                tool_name: text(invocation.get("tool_name")).unwrap_or_default(),
                page_id: text(payload.get("page_id")),
                title: text(payload.get("title")),
                html: text(patch.map_or_else(|| payload.get("html"), |patch| patch.get("html"))),
                element_id: text(patch.and_then(|patch| patch.get("element_id"))),
                argument_bytes: 0,
                truncated: false,
            };
        }
        let preview = payload
            .get("preview")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let fields = bcode_plugin_sdk::partial_json::partial_json_object_strings(preview);
        let patch = bcode_plugin_sdk::partial_json::partial_json_members(preview, false)
            .into_iter()
            .find(|(key, _)| key == "patch")
            .map(|(_, value)| bcode_plugin_sdk::partial_json::partial_json_object_strings(value));
        let (element_id, html) = patch.map_or_else(
            || (None, fields.get("html").cloned()),
            |mut patch| (patch.remove("element_id"), patch.remove("html")),
        );
        Self {
            tool_name: payload
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            page_id: fields.get("page_id").cloned(),
            title: fields.get("title").cloned(),
            html,
            element_id,
            argument_bytes: payload
                .get("argument_bytes")
                .and_then(Value::as_u64)
                .unwrap_or_default(),
            truncated: payload
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or_default(),
        }
    }

    /// The page written so far: sanitized, under the page's id when it is valid.
    #[must_use]
    pub fn page(&self) -> Option<PageRef> {
        let html = self.html.as_deref()?;
        let (html, _) = bcode_page::html::sanitize(html);
        let page_id = self
            .page_id
            .as_deref()
            .and_then(|id| bcode_page_models::PageId::new(id).ok())
            .unwrap_or_else(|| bcode_page::fence::inline_page_id(&html));
        Some(bcode_page::page_ref(
            page_id,
            None,
            self.title.clone(),
            bcode_page_models::PagePolicy::default(),
            &html,
            &std::collections::BTreeMap::new(),
        ))
    }

    /// One line saying what is being written: `Writing page Title…`, or
    /// `Updating #summary on report…` for a patch.
    #[must_use]
    pub fn summary(&self) -> String {
        if let Some(element) = &self.element_id {
            return format!(
                "Updating #{element} on {}…",
                self.page_id.as_deref().unwrap_or("a page")
            );
        }
        let name = self.title.as_deref().or(self.page_id.as_deref());
        let verb = if self.tool_name == crate::PAGE_UPDATE {
            "Updating page"
        } else {
            "Writing page"
        };
        name.map_or_else(|| format!("{verb}…"), |name| format!("{verb} {name}…"))
    }
}

/// A page tool call while its arguments stream: the page builds up as it is written, under the
/// host's streaming page renderer.
pub struct PageRequestDraftAdapter;

impl bcode_plugin_sdk::tui::PluginTuiVisualAdapter for PageRequestDraftAdapter {
    fn supports(&self, kind: &str) -> bool {
        kind == PAGE_REQUEST_DRAFT_SCHEMA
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
            summary: Some(PageDraft::of(payload).summary()),
            ..bcode_plugin_sdk::tui::PluginTuiToolPresentation::default()
        }
    }

    fn page(&self, _kind: &str, payload: &Value) -> Option<PageRef> {
        PageDraft::of(payload).page()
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
        let draft = PageDraft::of(payload);
        let mut rows = vec![tool_card_header(
            Span::styled("▤ ", style.accent),
            Span::styled(draft.summary(), style.title),
        )];
        if draft.truncated {
            #[allow(clippy::cast_precision_loss)] // Display only.
            let kib = draft.argument_bytes as f64 / 1024.0;
            rows.push(Line::from_spans(vec![Span::styled(
                format!("still writing ({kib:.0} KB)… the preview shows the start"),
                style.muted,
            )]));
        }
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(preview: &str) -> Value {
        serde_json::json!({
            "tool_name": "page_create",
            "preview": preview,
            "argument_bytes": preview.len(),
            "truncated": false,
        })
    }

    #[test]
    fn every_cut_of_the_arguments_decodes_a_prefix_of_the_page() {
        let arguments = serde_json::json!({
            "html": "<h1>Caf\u{e9} \"plan\"</h1>\n<p>\u{1f600} done</p>",
            "title": "Plan",
            "page_id": "plan",
        })
        .to_string();
        let complete = PageDraft::of(&payload(&arguments));
        let html = complete.html.clone().expect("html");
        assert_eq!(complete.title.as_deref(), Some("Plan"));
        assert_eq!(complete.page().expect("page").page_id.as_str(), "plan");
        for (cut, _) in arguments.char_indices() {
            let draft = PageDraft::of(&payload(&arguments[..cut]));
            if let Some(partial) = &draft.html {
                assert!(html.starts_with(partial.as_str()), "cut {cut}: {partial:?}");
            }
            // The title arrives after the html: the summary works without it.
            assert!(draft.summary().starts_with("Writing page"));
        }
        // Escapes split mid-`\uXXXX` never decode to a wrong character.
        let escaped = r#"{"html":"<p>caf\u00e"#;
        assert_eq!(
            PageDraft::of(&payload(escaped)).html.as_deref(),
            Some("<p>caf")
        );
    }

    #[test]
    fn patches_stream_their_replacement_element() {
        let mut payload = payload(
            r#"{"page_id":"report","patch":{"element_id":"summary","html":"<div id=\"summary\"><p>New"#,
        );
        payload["tool_name"] = Value::from(crate::PAGE_UPDATE);
        let draft = PageDraft::of(&payload);
        assert_eq!(draft.element_id.as_deref(), Some("summary"));
        assert_eq!(draft.summary(), "Updating #summary on report…");
        let page = draft.page().expect("the fragment streams as a page");
        assert!(page.html.as_deref().unwrap_or_default().contains("New"));
    }

    #[test]
    fn a_complete_request_shows_its_page() {
        let request = serde_json::json!({
            "page_id": "plan",
            "html": "<p>done</p>",
            "_bcode_invocation": {"tool_name": "page_create"},
        });
        let draft = PageDraft::of(&request);
        assert_eq!(draft.html.as_deref(), Some("<p>done</p>"));
        assert_eq!(draft.summary(), "Writing page plan…");
    }

    #[test]
    fn partial_html_is_sanitized() {
        let draft = PageDraft::of(&payload(
            r#"{"html":"<p>x</p><a href=\"javascript:alert(1)\">y</a><img src=\"javascr"#,
        ));
        let html = draft.page().expect("page").html.unwrap_or_default();
        assert!(!html.contains("javascript"), "{html}");
    }
}
