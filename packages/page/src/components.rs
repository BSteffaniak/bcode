//! Ready-made visual components for agent HTML: declarative `bc-*` elements the host expands
//! into plain HTML that the [base stylesheet](crate::style) draws.
//!
//! They need no script and degrade to readable text where styles are missing. The HTML of a
//! [`PageRef`](crate::models::PageRef) has them expanded; [`crate::export_html`] neither
//! expands them nor adds the stylesheet.
//!
//! * `<bc-flow>`: boxes and arrows. Children `<bc-node title="Parser" edge="parses">detail
//!   </bc-node>`, in order; `edge` labels the arrow into a node; `direction="down"` stacks
//!   them vertically.
//! * `<bc-steps>` with `<bc-step>` children: a flow that is always stacked vertically.
//! * `<bc-before-after title="...">` with `<bc-before>` and `<bc-after>` (each optionally
//!   `label="..."`): side-by-side cards, stacked when narrow.
//! * `<bc-timeline>` with `<bc-event when="#102" title="...">body</bc-event>`: an ordered
//!   sequence of steps, commits or layers.
//! * `<bc-stack-map>` with `<bc-layer pr="102" title="..." guide="g1">summary</bc-layer>`,
//!   bottom layer first: the stack drawn top-down, each layer linking to its guide.
//! * `<bc-callout kind="note|tip|important|warning|risk|question" title="...">`.
//! * `<bc-diagram type="mermaid" caption="...">source</bc-diagram>`: a Mermaid diagram (see
//!   [`crate::diagrams`]).
//! * `<bc-impact>` with `<bc-area path="src/a.rs" change="added|modified|removed|renamed"
//!   weight="high|medium|low">note</bc-area>`: a grid of the files or areas a change touches.

use std::fmt::Write as _;

use crate::html::{BridgeElement, BridgeRewriter, rewrite_bridge, url_component};

/// Elements this module expands.
pub const COMPONENTS: [&str; 15] = [
    "bc-flow",
    "bc-node",
    "bc-before-after",
    "bc-before",
    "bc-after",
    "bc-timeline",
    "bc-event",
    "bc-stack-map",
    "bc-layer",
    "bc-callout",
    "bc-diagram",
    "bc-impact",
    "bc-area",
    "bc-step",
    "bc-steps",
];

/// Whether `name` is a component element.
#[must_use]
pub fn is_component(name: &str) -> bool {
    COMPONENTS.contains(&name)
}

/// How components link to the review (files, layer guides).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ComponentLinks {
    /// `bcode://` links the host follows.
    #[default]
    Bcode,
    /// No links: the place is named (a page read outside Bcode).
    None,
}

/// The `bcode://` target of a stack layer's guide: by guide id, or by pull request number.
#[must_use]
pub fn layer_href(guide: Option<&str>, pr: Option<&str>) -> Option<String> {
    match (guide, pr) {
        (Some(guide), _) => Some(format!("bcode://guide?id={}", url_component(guide))),
        (None, Some(pr)) => Some(format!("bcode://guide?pr={}", url_component(pr))),
        (None, None) => None,
    }
}

/// What a `bcode://guide?...` link names: a guide id, or a pull request number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuideTarget {
    /// A guide by id.
    Guide(String),
    /// The guide of a stack layer by pull request number.
    PullRequest(u64),
}

/// The guide a `bcode://guide?...` link names.
#[must_use]
pub fn guide_of_href(href: &str) -> Option<GuideTarget> {
    let query = href.trim().strip_prefix("bcode://guide?")?;
    for pair in query.split('&') {
        if let Some(id) = pair.strip_prefix("id=").filter(|id| !id.is_empty()) {
            return Some(GuideTarget::Guide(decode(id)));
        }
        if let Some(pr) = pair.strip_prefix("pr=") {
            return decode(pr)
                .trim_start_matches('#')
                .parse()
                .ok()
                .map(GuideTarget::PullRequest);
        }
    }
    None
}

fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let Some(hex) = text.get(index + 1..index + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn class_word(value: &str) -> String {
    value
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '-')
        .collect::<String>()
        .to_ascii_lowercase()
}

/// Expands component elements; other bridge elements are left to the caller.
#[derive(Debug, Default)]
pub struct Components {
    links: ComponentLinks,
    /// Nodes started in each open flow, innermost last.
    flows: Vec<(usize, bool)>,
}

impl Components {
    /// An expander linking as `links` says.
    #[must_use]
    pub const fn new(links: ComponentLinks) -> Self {
        Self {
            links,
            flows: Vec::new(),
        }
    }

    /// Markup for the start of `element` when it is a component.
    pub fn start(&mut self, element: &BridgeElement) -> Option<String> {
        let attribute = |name: &str| element.attribute(name).map(escape);
        let class = element
            .attribute("class")
            .map(|class| format!(" {}", escape(class)))
            .unwrap_or_default();
        let id = element
            .attribute("id")
            .map(|id| format!(" id=\"{}\"", escape(id)))
            .unwrap_or_default();
        Some(match element.name.as_str() {
            "bc-flow" | "bc-steps" => {
                let down = element.attribute("direction").is_some_and(|direction| {
                    matches!(
                        direction.to_ascii_lowercase().as_str(),
                        "down" | "vertical" | "column"
                    )
                }) || element.name == "bc-steps";
                self.flows.push((0, down));
                let mut out = format!(
                    "<div class=\"bc-flow{}{class}\"{id} role=\"list\">",
                    if down { " bc-flow-down" } else { "" }
                );
                if let Some(title) = attribute("title") {
                    let _ = write!(out, "<p class=\"bc-ba-title\">{title}</p>");
                }
                out
            }
            "bc-node" | "bc-step" => self.node(element, &class, &id),
            "bc-before-after" => {
                let mut out = format!("<div class=\"bc-ba{class}\"{id}>");
                if let Some(title) = attribute("title") {
                    let _ = write!(out, "<p class=\"bc-ba-title\">{title}</p>");
                }
                out
            }
            "bc-before" | "bc-after" => {
                let before = element.name == "bc-before";
                let label = attribute("label")
                    .or_else(|| attribute("title"))
                    .unwrap_or_else(|| if before { "Before" } else { "After" }.to_owned());
                format!(
                    "<div class=\"bc-ba-side {}{class}\"{id}><p class=\"bc-ba-label\">{} {label}</p>",
                    if before { "bc-before" } else { "bc-after" },
                    if before { "◀" } else { "▶" },
                )
            }
            "bc-timeline" => format!("<ol class=\"bc-timeline{class}\"{id}>"),
            "bc-event" => {
                let mut out =
                    format!("<li class=\"bc-event{class}\"{id}><div class=\"bc-event-head\">●");
                if let Some(when) = attribute("when") {
                    let _ = write!(out, " <span class=\"bc-event-when\">{when}</span>");
                }
                if let Some(title) = attribute("title") {
                    let _ = write!(out, " <span class=\"bc-event-title\">{title}</span>");
                }
                out.push_str("</div><div class=\"bc-event-body\">");
                out
            }
            "bc-stack-map" => format!("<div class=\"bc-stack{class}\"{id} role=\"list\">"),
            "bc-layer" => self.layer(element, &class, &id),
            "bc-callout" => Self::callout(element, &class, &id),
            "bc-diagram" => Self::diagram(element, &class, &id),
            "bc-impact" => format!("<div class=\"bc-impact{class}\"{id} role=\"list\">"),
            "bc-area" => self.area(element, &class, &id),
            _ => return None,
        })
    }

    fn node(&mut self, element: &BridgeElement, class: &str, id: &str) -> String {
        let attribute = |name: &str| element.attribute(name).map(escape);
        let (count, down) = self.flows.last().copied().unwrap_or((0, false));
        if let Some(flow) = self.flows.last_mut() {
            flow.0 += 1;
        }
        let mut out = format!("<div class=\"bc-flow-step{class}\"{id} role=\"listitem\">");
        if count > 0 {
            let glyph = if down { "↓" } else { "→" };
            match attribute("edge").or_else(|| attribute("label")) {
                Some(edge) if down => {
                    let _ = write!(out, "<span class=\"bc-flow-arrow\">{glyph} {edge}</span>");
                }
                Some(edge) => {
                    let _ = write!(out, "<span class=\"bc-flow-arrow\">─ {edge} ─▶</span>");
                }
                None if down => {
                    let _ = write!(out, "<span class=\"bc-flow-arrow\">{glyph}</span>");
                }
                None => out.push_str("<span class=\"bc-flow-arrow\">──▶</span>"),
            }
        }
        out.push_str("<div class=\"bc-node\">");
        if let Some(title) = attribute("title") {
            let _ = write!(out, "<div class=\"bc-node-title\">{title}</div>");
        }
        out.push_str("<div class=\"bc-node-detail\">");
        out
    }

    fn layer(&self, element: &BridgeElement, class: &str, id: &str) -> String {
        let attribute = |name: &str| element.attribute(name).map(escape);
        let pr = element
            .attribute("pr")
            .map(|pr| pr.trim_start_matches('#').to_owned());
        let href = match self.links {
            ComponentLinks::Bcode => layer_href(element.attribute("guide"), pr.as_deref()),
            ComponentLinks::None => None,
        };
        let mut out = format!("<div class=\"bc-layer{class}\"{id} role=\"listitem\">");
        let label = pr.as_ref().map(|pr| format!("#{}", escape(pr)));
        let title = attribute("title");
        let head = match (label, title) {
            (Some(label), Some(title)) => format!(
                "<span class=\"bc-layer-pr\">{label}</span> <span class=\"bc-layer-title\">{title}</span>"
            ),
            (Some(label), None) => format!("<span class=\"bc-layer-pr\">{label}</span>"),
            (None, Some(title)) => format!("<span class=\"bc-layer-title\">{title}</span>"),
            (None, None) => String::new(),
        };
        match href {
            Some(href) => {
                let _ = write!(
                    out,
                    "<a class=\"bc-layer-link\" href=\"{}\">{head}</a>",
                    escape(&href)
                );
            }
            None => out.push_str(&head),
        }
        if let Some(status) = attribute("status") {
            let _ = write!(out, " <span class=\"bc-change\">· {status}</span>");
        }
        out.push_str("<div class=\"bc-layer-summary\">");
        out
    }

    fn callout(element: &BridgeElement, class: &str, id: &str) -> String {
        let attribute = |name: &str| element.attribute(name).map(escape);
        let kind = element
            .attribute("kind")
            .or_else(|| element.attribute("type"))
            .map_or_else(|| "note".to_owned(), class_word);
        let (glyph, word) = match kind.as_str() {
            "tip" => ("✓", "Tip"),
            "important" => ("!", "Important"),
            "warning" | "caution" => ("⚠", "Warning"),
            "risk" | "danger" => ("⚠", "Risk"),
            "question" => ("?", "Question"),
            _ => ("ℹ", "Note"),
        };
        let title = attribute("title").unwrap_or_else(|| word.to_owned());
        format!(
            "<aside class=\"bc-callout bc-callout-{kind}{class}\"{id}><p class=\"bc-callout-title\">{glyph} {title}</p>"
        )
    }

    fn diagram(element: &BridgeElement, class: &str, id: &str) -> String {
        let attribute = |name: &str| element.attribute(name).map(escape);
        let kind = element
            .attribute("type")
            .or_else(|| element.attribute("kind"))
            .unwrap_or("mermaid")
            .to_ascii_lowercase();
        let caption = attribute("caption")
            .or_else(|| attribute("title"))
            .map(|caption| format!(" data-caption=\"{caption}\""))
            .unwrap_or_default();
        if kind == "mermaid" {
            format!("<pre class=\"mermaid{class}\"{id}{caption}>")
        } else {
            format!("<pre class=\"bc-diagram-source{class}\"{id}{caption}>")
        }
    }

    fn area(&self, element: &BridgeElement, class: &str, id: &str) -> String {
        let attribute = |name: &str| element.attribute(name).map(escape);
        let change = element.attribute("change").map(class_word);
        let weight = element.attribute("weight").map(class_word);
        let mut classes = String::from("bc-area");
        if let Some(change) = &change {
            let _ = write!(classes, " bc-area-{change}");
        }
        if let Some(weight) = &weight {
            let _ = write!(classes, " bc-weight-{weight}");
        }
        let mut out = format!(
            "<div class=\"{classes}{class}\"{id} role=\"listitem\"><div class=\"bc-area-head\">"
        );
        let path = element
            .attribute("path")
            .or_else(|| element.attribute("file"));
        let name = attribute("title").or_else(|| path.map(escape));
        match (path, name, self.links) {
            (Some(path), Some(name), ComponentLinks::Bcode) => {
                let _ = write!(
                    out,
                    "<a class=\"bc-file\" href=\"bcode://open?file={}\">{name}</a>",
                    escape(&url_component(path))
                );
            }
            (_, Some(name), _) => {
                let _ = write!(out, "<span class=\"bc-file\">{name}</span>");
            }
            _ => {}
        }
        let mut tags = Vec::new();
        if let Some(change) = element.attribute("change") {
            tags.push(escape(change));
        }
        if let Some(weight) = element.attribute("weight") {
            tags.push(format!("{} impact", escape(weight)));
        }
        if !tags.is_empty() {
            let _ = write!(
                out,
                " <span class=\"bc-change\">{}</span>",
                tags.join(" · ")
            );
        }
        out.push_str("</div><div class=\"bc-area-note\">");
        out
    }

    /// Markup for the end of `element` when it is a component.
    pub fn end(&mut self, element: &BridgeElement) -> Option<String> {
        Some(
            match element.name.as_str() {
                "bc-flow" | "bc-steps" => {
                    self.flows.pop();
                    "</div>"
                }
                "bc-node" | "bc-step" => "</div></div></div>",
                "bc-before-after" | "bc-before" | "bc-after" | "bc-stack-map" | "bc-impact" => {
                    "</div>"
                }
                "bc-timeline" => "</ol>",
                "bc-event" => "</div></li>",
                "bc-layer" | "bc-area" => "</div></div>",
                "bc-callout" => "</aside>",
                "bc-diagram" => "</pre>",
                _ => return None,
            }
            .to_owned(),
        )
    }
}

struct Expander {
    components: Components,
}

impl BridgeRewriter for Expander {
    fn start(&mut self, element: &BridgeElement) -> Option<String> {
        self.components.start(element)
    }

    fn end(&mut self, element: &BridgeElement) -> Option<String> {
        self.components.end(element)
    }
}

/// `html` with its component elements expanded (other `bc-*` elements kept as written).
#[must_use]
pub fn expand(html: &str, links: ComponentLinks) -> String {
    let lower = html.to_ascii_lowercase();
    if !COMPONENTS
        .iter()
        .any(|name| lower.contains(&format!("<{name}")))
    {
        return html.to_owned();
    }
    rewrite_bridge(
        html,
        &mut Expander {
            components: Components::new(links),
        },
    )
}

/// The component elements `html` uses, first use first.
#[must_use]
pub fn used(html: &str) -> Vec<String> {
    struct Used(Vec<String>);
    impl BridgeRewriter for Used {
        fn start(&mut self, element: &BridgeElement) -> Option<String> {
            if is_component(&element.name) && !self.0.contains(&element.name) {
                self.0.push(element.name.clone());
            }
            None
        }
        fn end(&mut self, _element: &BridgeElement) -> Option<String> {
            None
        }
    }
    let mut used = Used(Vec::new());
    let _ = rewrite_bridge(html, &mut used);
    used.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_flow_becomes_boxes_joined_by_labelled_arrows() {
        let html = expand(
            "<bc-flow><bc-node title=\"Filing\">raw rows</bc-node><bc-node title=\"Parser\" edge=\"parses\">typed</bc-node></bc-flow>",
            ComponentLinks::Bcode,
        );
        assert!(
            html.starts_with("<div class=\"bc-flow\" role=\"list\">"),
            "{html}"
        );
        assert_eq!(html.matches("class=\"bc-node\"").count(), 2);
        assert_eq!(
            html.matches("bc-flow-arrow").count(),
            1,
            "one arrow between two nodes"
        );
        assert!(html.contains("─ parses ─▶"));
        assert!(html.contains("<div class=\"bc-node-title\">Filing</div>"));
        let down = expand(
            "<bc-flow direction=\"down\"><bc-node>a</bc-node><bc-node>b</bc-node></bc-flow>",
            ComponentLinks::Bcode,
        );
        assert!(down.contains("bc-flow-down") && down.contains('↓'));
    }

    #[test]
    fn before_after_stack_map_and_impact_link_as_asked() {
        let html = expand(
            "<bc-before-after title=\"Texas\"><bc-before>one class</bc-before><bc-after>two</bc-after></bc-before-after>\
             <bc-stack-map><bc-layer pr=\"#102\" title=\"Add a branch\">adds it</bc-layer></bc-stack-map>\
             <bc-impact><bc-area path=\"src/a b.rs\" change=\"modified\" weight=\"high\">note</bc-area></bc-impact>",
            ComponentLinks::Bcode,
        );
        assert!(html.contains("◀ Before") && html.contains("▶ After"));
        assert!(html.contains("href=\"bcode://guide?pr=102\""), "{html}");
        assert!(
            html.contains("href=\"bcode://open?file=src/a%20b.rs\""),
            "{html}"
        );
        assert!(html.contains("bc-area-modified bc-weight-high"));
        let unlinked = expand(
            "<bc-stack-map><bc-layer guide=\"g1\" pr=\"7\">x</bc-layer></bc-stack-map>",
            ComponentLinks::None,
        );
        assert!(!unlinked.contains("href"), "{unlinked}");
        assert!(unlinked.contains("#7"));
        assert_eq!(
            guide_of_href(&layer_href(Some("g 1"), None).unwrap()),
            Some(GuideTarget::Guide("g 1".to_owned()))
        );
        assert_eq!(
            guide_of_href("bcode://guide?pr=%23102"),
            Some(GuideTarget::PullRequest(102))
        );
    }

    #[test]
    fn callouts_timelines_and_diagrams_expand_and_unknown_elements_stay() {
        let html = expand(
            "<bc-callout kind=\"risk\" title=\"Data loss\"><p>x</p></bc-callout>\
             <bc-timeline><bc-event when=\"#1\" title=\"Start\">b</bc-event></bc-timeline>\
             <bc-diagram caption=\"Flow\">graph TD; A--&gt;B</bc-diagram><bc-cite ref=\"c1\">x</bc-cite>",
            ComponentLinks::Bcode,
        );
        assert!(html.contains("<aside class=\"bc-callout bc-callout-risk\"><p class=\"bc-callout-title\">⚠ Data loss</p>"));
        assert!(html.contains("<span class=\"bc-event-when\">#1</span>"));
        assert!(
            html.contains("<pre class=\"mermaid\" data-caption=\"Flow\">graph TD; A--&gt;B</pre>"),
            "{html}"
        );
        assert!(html.contains("<bc-cite ref=\"c1\">x</bc-cite>"));
        assert_eq!(
            used("<bc-flow><bc-node>a</bc-node></bc-flow><bc-cite ref=\"1\">x</bc-cite>"),
            ["bc-flow", "bc-node"]
        );
    }
}
