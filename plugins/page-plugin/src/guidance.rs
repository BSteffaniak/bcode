//! System-prompt guidance on when to show answers as pages.
//!
//! The plugin provides [`bcode_plugin_sdk::prompt_contribution::INTERFACE_ID`]: each model
//! turn it adds one section telling the model how to write inline `page` fences and when a page
//! explains better than Markdown. The section follows the plugin's `guidance` setting
//! (`[plugins.config."bcode.page"] guidance`):
//!
//! * `proactive` (default): use a page whenever a visual or interactive view beats prose.
//! * `on_request`: describe pages, but use them only when the user asks for a visual.
//! * `off`: contribute nothing.
//!
//! Nothing is contributed when `[page] inline` is off, since fences then show only their
//! fallback text, or when a delegated child's replies go to its parent agent rather than a
//! person. The answer depends only on the request and configuration, so provider prompt
//! caches stay valid.

use bcode_plugin_sdk::prelude::*;
use bcode_plugin_sdk::prompt_contribution::{
    OP_CONTRIBUTE, PromptAudience, PromptContributionRequest, PromptContributionResponse,
    PromptSection,
};

use crate::{PAGE_CREATE, PluginPageConfig};

/// How strongly the model is steered toward pages.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GuidanceMode {
    /// Use a page whenever a visual or interactive view explains better than prose.
    #[default]
    Proactive,
    /// Explain pages, but use them only when the user asks for a visual.
    OnRequest,
    /// Contribute no guidance.
    Off,
}

impl GuidanceMode {
    /// The mode a configured value names; absent or unrecognized values keep the default.
    #[must_use]
    pub fn parse(value: Option<&str>) -> Self {
        match value.map(str::trim) {
            Some("on_request" | "on-request") => Self::OnRequest,
            Some("off" | "disabled" | "false") => Self::Off,
            _ => Self::Proactive,
        }
    }
}

/// Section heading.
const HEADING: &str = "Showing things as pages";

/// How to write a fence; shared by both modes.
const SYNTAX: &str = "This interface renders HTML. A fenced block at the top level of your \
reply whose info string is `page id=<name> title=\"…\"` (three backticks, then `page`) renders \
as a live page while you write it: HTML, CSS, inline SVG and JavaScript (DOM, canvas, \
Chart.js/D3 from pinned CDN URLs); `<pre class=\"mermaid\">` blocks draw offline. Reusing an \
`id=` in a later reply makes a new version of that page.";

/// When to use a page, proactive mode.
const PROACTIVE: &str = "Prefer a page over Markdown whenever a picture or an interactive view \
explains better than prose: architecture and data-flow diagrams, sequences and state machines, \
before/after or option comparisons, tables to sort or filter, timelines, metrics and charts, and \
walkthroughs of a complex change or concept. Keep the prose around it to a short lead-in and \
takeaway. Use plain Markdown for short answers, simple edits, and anything the user must copy \
as text (commands, code to paste).";

/// When to use a page, on-request mode.
const ON_REQUEST: &str = "Answer in Markdown by default; write a page only when the user asks \
for a visual, diagram, chart or page.";

/// How to make a page look right; shared by both modes.
const DESIGN: &str = "Leave the root background unset so the page takes the terminal theme, \
keep text in HTML rather than only inside SVG or canvas, prefer flex/grid layouts, and make \
controls real `<button>`, `<input>` and `<select>` elements. `<bc-flow>`, \
`<bc-before-after>`, `<bc-timeline>` and `<bc-callout>` give quick structured visuals.";

/// Extra line when the page tools are offered.
const TOOLS: &str = "Use `page_create` instead of a fence for large or asset-heavy pages, or \
ones you will patch with `page_update`.";

/// Sections for a turn: one guidance section unless `mode` is off, inline pages are off, or no
/// person reads the replies.
#[must_use]
pub fn prompt_sections(
    request: &PromptContributionRequest,
    mode: GuidanceMode,
    inline: bool,
) -> Vec<PromptSection> {
    let when = match mode {
        GuidanceMode::Off => return Vec::new(),
        _ if !inline || request.audience != PromptAudience::User => return Vec::new(),
        GuidanceMode::Proactive => PROACTIVE,
        GuidanceMode::OnRequest => ON_REQUEST,
    };
    let mut text = format!("{SYNTAX}\n{when}\n{DESIGN}");
    if request.offers(PAGE_CREATE) {
        text.push('\n');
        text.push_str(TOOLS);
    }
    vec![PromptSection::new(HEADING, text)]
}

/// Answers a prompt-contribution request from the plugin configuration.
pub fn invoke(context: &NativeServiceContext) -> ServiceResponse {
    let sections = match (
        context.request.operation.as_str(),
        context.request.payload_json::<PromptContributionRequest>(),
    ) {
        (OP_CONTRIBUTE, Ok(request)) => {
            let config = PluginPageConfig::of(context);
            prompt_sections(
                &request,
                GuidanceMode::parse(config.guidance.as_deref()),
                config.inline.unwrap_or(true),
            )
        }
        _ => Vec::new(),
    };
    ServiceResponse::json(&PromptContributionResponse { sections }).unwrap_or_else(|_| {
        ServiceResponse::error("encode_failed", "page response encoding failed")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_plugin_sdk::prompt_contribution::MAX_TOTAL_BYTES;

    /// No sections.
    const NONE: Vec<PromptSection> = Vec::new();

    fn request(tools: &[&str]) -> PromptContributionRequest {
        PromptContributionRequest {
            session_id: "s".to_owned(),
            agent_id: Some("build".to_owned()),
            offered_tools: tools.iter().map(|tool| (*tool).to_owned()).collect(),
            working_directory: None,
            ..Default::default()
        }
    }

    #[test]
    fn proactive_guidance_is_one_bounded_section() {
        let sections = prompt_sections(
            &request(&[PAGE_CREATE, crate::PAGE_UPDATE]),
            GuidanceMode::Proactive,
            true,
        );
        assert_eq!(sections.len(), 1);
        assert!(sections[0].is_within_bounds());
        assert!(sections[0].text.len() <= MAX_TOTAL_BYTES);
        assert!(sections[0].text.contains("Prefer a page"));
    }

    #[test]
    fn off_or_inline_disabled_contributes_nothing() {
        assert_eq!(
            prompt_sections(&request(&[]), GuidanceMode::Off, true),
            NONE
        );
        assert_eq!(
            prompt_sections(&request(&[]), GuidanceMode::Proactive, false),
            NONE
        );
        assert_eq!(
            prompt_sections(&request(&[]), GuidanceMode::OnRequest, false),
            NONE
        );
    }

    #[test]
    fn delegated_children_get_no_page_guidance() {
        for audience in [PromptAudience::ParentAgent, PromptAudience::Unrecognized] {
            let request = PromptContributionRequest {
                audience,
                ..request(&[PAGE_CREATE])
            };
            assert_eq!(
                prompt_sections(&request, GuidanceMode::Proactive, true),
                NONE
            );
            assert_eq!(
                prompt_sections(&request, GuidanceMode::OnRequest, true),
                NONE
            );
        }
    }

    #[test]
    fn on_request_guidance_only_uses_pages_when_asked() {
        let sections = prompt_sections(&request(&[]), GuidanceMode::OnRequest, true);
        assert_eq!(sections.len(), 1);
        assert!(sections[0].is_within_bounds());
        assert!(sections[0].text.contains("only when the user asks"));
        assert!(!sections[0].text.contains("Prefer a page"));
    }

    #[test]
    fn page_tools_are_named_only_when_offered() {
        let without = prompt_sections(&request(&["shell.run"]), GuidanceMode::Proactive, true);
        assert!(!without[0].text.contains(PAGE_CREATE));
        let with = prompt_sections(&request(&[PAGE_CREATE]), GuidanceMode::Proactive, true);
        assert!(with[0].text.contains(PAGE_CREATE));
    }

    #[test]
    fn the_same_request_gets_the_same_answer() {
        let request = request(&[PAGE_CREATE]);
        assert_eq!(
            prompt_sections(&request, GuidanceMode::Proactive, true),
            prompt_sections(&request, GuidanceMode::Proactive, true),
        );
    }

    #[test]
    fn the_plugin_service_follows_its_configuration() {
        use bcode_plugin_sdk::RustPlugin as _;
        use bcode_plugin_sdk::prompt_contribution::INTERFACE_ID;
        let mut plugin = crate::PagePlugin::default();
        let mut ask = |config: serde_json::Value| -> PromptContributionResponse {
            let response = plugin.invoke_service(NativeServiceContext {
                plugin_id: bcode_page_models::PAGE_PLUGIN_ID.into(),
                request: ServiceRequest {
                    interface_id: INTERFACE_ID.into(),
                    operation: OP_CONTRIBUTE.into(),
                    payload: serde_json::to_vec(&request(&[PAGE_CREATE])).unwrap(),
                },
                config: bcode_plugin_sdk::PluginConfigContext {
                    config,
                    ..Default::default()
                },
                events: bcode_plugin_sdk::ServiceEventEmitter::default(),
                cancellation: bcode_plugin_sdk::ServiceCancellation::default(),
                bridge: bcode_plugin_sdk::ServiceBridge::default(),
                transient_progress_limits: bcode_plugin_sdk::TransientProgressLimits::default(),
            });
            serde_json::from_slice(&response.payload).unwrap()
        };
        assert_eq!(ask(serde_json::Value::Null).sections.len(), 1);
        assert_eq!(ask(serde_json::json!({"inline": true})).sections.len(), 1);
        assert_eq!(ask(serde_json::json!({"guidance": "off"})).sections, NONE);
        assert_eq!(ask(serde_json::json!({"inline": false})).sections, NONE);
    }

    #[test]
    fn configured_values_parse_and_unknown_values_keep_the_default() {
        assert_eq!(GuidanceMode::parse(None), GuidanceMode::Proactive);
        assert_eq!(GuidanceMode::parse(Some("off")), GuidanceMode::Off);
        assert_eq!(
            GuidanceMode::parse(Some("on_request")),
            GuidanceMode::OnRequest
        );
        assert_eq!(
            GuidanceMode::parse(Some("sometimes")),
            GuidanceMode::Proactive
        );
    }
}
