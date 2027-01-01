//! Guide templates: the sections a guide must have and the sections it may add.
//!
//! `default` and `explain` require core sections (purpose, scope, reading order); adaptive sections
//! from the catalog are included only with cited evidence. Built-in templates are `default`
//! (explainer first: what the change does, before → after, how it works, a layer map for stacks and
//! key concepts, then the walkthrough), `explain` (file-set and repository reviews with no diff),
//! `freeform` (only purpose is required) and `page` (the whole guide as one HTML page whose
//! `<bc-section>` parts are its outline); configured templates extend them (see
//! [`super::config`]). Sections of every template may use HTML bodies.

use super::config::{GuideConfig, TemplateSection};
use bcode_code_review_models::SectionKind;
use serde::Serialize;

/// Section key of the purpose section.
pub const PURPOSE: &str = "purpose";
/// Section key of the scope section.
pub const SCOPE: &str = "scope";
/// Section key of the reading order section.
pub const READING_ORDER: &str = "reading_order";
/// Section key of the before → after section.
pub const BEFORE_AFTER: &str = "before_after";
/// Section key of the how-it-works section.
pub const HOW_IT_WORKS: &str = "how_it_works";
/// Section key of a stack guide's layer map.
pub const LAYER_MAP: &str = "layer_map";
/// Section key of the key concepts section.
pub const KEY_CONCEPTS: &str = "key_concepts";
/// Section key of the single section of a guide written as one HTML page.
pub const PAGE: &str = bcode_code_review_models::GUIDE_PAGE_SECTION_KEY;

/// How sections are written: HTML first with visual components, citations and file links,
/// and designing for the terminal and the browser.
pub const HTML_BODY_GUIDANCE: &str = "Write teaching sections as HTML (body_format html). \
They render in the review panel, the browser view and exports in the reviewer's theme: tables, \
links, code, lists, quotes and headings are styled for you, so add no colors, fonts or page \
background. Write for a newcomer to this code from the first draft: start with the real-world \
problem as an everyday question (for example: did the source really list zero reports, or did \
its website fail to load?), then show how the code tells the cases apart and why that matters. \
Use plain language everywhere — headings, diagram labels, buttons and changing results, not \
only the introduction — and explain every necessary term where it first appears (\"a snapshot \
is a saved copy of a list\"). Teach with pictures: how_it_works must contain a diagram, \
before_after a comparison (cards, a table or a diagram), layer_map a stack map and \
key_concepts a structured glossary; a write tells you when a section is missing its visual. \
Bcode draws these components \
itself (no CSS or script needed; keep their text short):\n\
* Flow, boxes and arrows: <bc-flow><bc-node title=\"Filing\">raw rows</bc-node><bc-node \
title=\"Parser\" edge=\"parses\">typed rows</bc-node><bc-node title=\"Gold\" \
edge=\"selects\">complete evidence</bc-node></bc-flow> (direction=\"down\" stacks it).\n\
* Before/after cards: <bc-before-after title=\"Texas cover sheet\"><bc-before>one class per \
row</bc-before><bc-after>a class per branch <bc-cite ref=\"c2\">…</bc-cite></bc-after>\
</bc-before-after>, one per behavior that changes.\n\
* Timeline: <bc-timeline><bc-event when=\"#102\" title=\"Parser\">what happens</bc-event>\
</bc-timeline>.\n\
* Stack map, bottom layer first: <bc-stack-map><bc-layer pr=\"102\" title=\"Add the parser\">what \
it adds</bc-layer></bc-stack-map>; each layer links to its own guide.\n\
* Callout: <bc-callout kind=\"warning\" title=\"Data loss\">…</bc-callout> (kind note, tip, \
important, warning, risk or question).\n\
* Impact grid: <bc-impact><bc-area path=\"src/a.rs\" change=\"modified\" weight=\"high\">what \
changes</bc-area></bc-impact>.\n\
* Diagram: <bc-diagram type=\"mermaid\" caption=\"Request path\">sequenceDiagram\n\
A->>B: request</bc-diagram> for graphs a flow cannot hold (sequences, states, branching). \
Bcode draws Mermaid itself, offline: as an image in the panel where the terminal shows images \
(as box-drawing text otherwise) and as SVG in the browser view and exports. A ```mermaid fence in \
a markdown body is drawn the same way.\n\
Use <table> (a header row, one row per item) for comparisons with several columns and \
<dl><dt>Term</dt><dd>meaning</dd></dl> for glossaries. Markdown (the default body_format) suits \
short prose sections such as scope and reading-order steps. In HTML, cite with <bc-cite \
ref=\"c3\">the claim's words</bc-cite> (an existing citation id, or ref=\"2\" for the second \
entry of the operation's citations) or inline with <bc-cite file=\"path\" lines=\"10-20\" \
side=\"new\" quote=\"text at those lines\">the claim's words</bc-cite>; inline citations are \
checked and stored like the citations list, and an unverified one is kept and marked. Link a \
file with <bc-file path=\"path\" line=\"10\">text</bc-file>. Design for the terminal (text, \
borders, tables and colors as cells; SVG and images as terminal images) and a browser: \
semantic elements, tables, flex and grid with relative units, alt text or a figcaption for \
every SVG and image, no fixed pixel widths and nothing that needs hover. Build interaction \
into the first draft with inline scripts alongside the section's visual component \
(<bc-stack-map>, <bc-flow>, <bc-diagram>, <bc-before-after>, <table> or <dl>) wherever it \
teaches cause and effect — keyboard-accessible layer controls beside a <bc-stack-map>, a \
timeline to scrub, or a stepper that lets one update fail and shows which changes survive \
(buttons, toggles, a range, a canvas) — so each control visibly changes the result and shows \
why it matters rather than serving as decoration, and never replaces the required visual. \
Label controls and results \
in plain language, keep diff citations/links alongside them, and use real <button>, <input> \
and <select> elements so every control works by mouse and by keyboard. Scripts run in the \
terminal and the browser when the reviewer allows page scripts, the section must read \
completely without them, and nothing loads from the network.";

/// How a guide written as one HTML page is written.
pub const PAGE_GUIDANCE: &str = "Write the whole guide as one page section: put_section with \
kind page, body_format html and the page as the body. Structure it with <bc-section \
id=\"overview\" title=\"Overview\">...</bc-section> elements: each becomes an entry of the \
guide's outline that the reviewer steps through, and its citations are the ones inside it, so a \
stale citation marks its part stale. Write each part's visible heading yourself. Start with \
the real-world problem as an everyday question, use plain language everywhere (headings, \
diagram labels, buttons and changing results, explaining necessary terms where they first \
appear), and build visuals and interactive cause-and-effect controls into the first draft \
(real keyboard-accessible buttons and inputs that visibly change the result, keeping links to \
the diff): teach first, with a visual in every teaching part (what the change does; before → \
after as <bc-before-after> cards; how it works as a <bc-flow> or <bc-diagram \
type=\"mermaid\">; a <bc-stack-map> for stacks; key concepts as a <dl>), then walk through \
the evidence in the order that builds understanding, citing every claim.";

/// Sections the `default` template explains the change with before its walkthrough: key,
/// title, what it should say, and when it applies (empty for always).
pub const EXPLAINER_SECTIONS: [(&str, &str, &str, &str); 4] = [
    (
        BEFORE_AFTER,
        "Before → after",
        "The behavior before and after the change in plain language, in HTML: <bc-before-after> \
         cards, one per behavior that changes (or a <table> with a row per behavior), each cited.",
        "",
    ),
    (
        HOW_IT_WORKS,
        "How it works",
        "A plain-language diagram (and an interactive stepper, scrubber or toggle when it \
         teaches cause and effect, with keyboard-accessible controls that visibly change the \
         result) of the real components and data flow the change adds or alters, explaining \
         necessary code terms where they first appear: a <bc-flow> for a pipeline, a \
         <bc-diagram type=\"mermaid\"> for sequences, states or branching; then a short \
         explanation citing where each part lives.",
        "",
    ),
    (
        LAYER_MAP,
        "Layer map",
        "Stack guides only: a <bc-stack-map>, bottom layer first, each <bc-layer pr title> \
         saying in plain language what the layer adds and what it builds on, covering every \
         layer; keep <bc-stack-map> when adding keyboard-accessible interactive controls \
         alongside it so the section stays readable without scripts.",
        "stack",
    ),
    (
        KEY_CONCEPTS,
        "Key concepts",
        "A plain-language glossary as a <dl> (or a <table>): each necessary type, term and state \
         a newcomer needs, explained in everyday words, one cited line each.",
        "",
    ),
];

/// The built-in templates.
pub const BUILT_IN: [&str; 4] = ["default", "explain", "freeform", "page"];

/// Adaptive sections: included only with cited evidence.
pub const ADAPTIVE_SECTIONS: [(&str, &str); 15] = [
    ("risks", "Risks"),
    ("behavior_changes", "Behavior changes"),
    ("api_changes", "API and contract changes"),
    ("data_migrations", "Data and migrations"),
    ("security", "Security"),
    ("performance", "Performance"),
    ("concurrency", "Concurrency"),
    ("error_handling", "Error handling"),
    ("tests", "Tests and coverage gaps"),
    ("config_rollout", "Configuration and rollout"),
    ("dependencies", "Dependencies"),
    ("ui", "UI"),
    ("deleted_code", "Deleted code"),
    ("follow_ups", "Follow-ups"),
    ("open_questions", "Open questions"),
];

/// Extra sections the `explain` template offers.
const EXPLAIN_SECTIONS: [(&str, &str, &str); 4] = [
    (
        "architecture",
        "Architecture",
        "How the code is organized and how its parts fit together.",
    ),
    (
        "entry_points",
        "Entry points",
        "Where execution or use starts, with citations.",
    ),
    (
        "invariants",
        "Invariants",
        "What must stay true, and where the code relies on it.",
    ),
    ("risks", "Risks", "What is fragile or surprising."),
];

/// Extends chains followed at most.
const MAX_EXTENDS: usize = 8;

/// A template resolved through its extends chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedTemplate {
    /// Its name.
    pub name: String,
    /// Section keys a guide must have.
    pub required_sections: Vec<String>,
    /// Sections the template adds, with what they should say and when they apply.
    pub sections: Vec<TemplateSectionView>,
    /// Adaptive section keys and titles, included only with cited evidence.
    pub adaptive_sections: Vec<SectionChoice>,
    /// How its sections are written: when to use HTML bodies and the elements they use, and for
    /// the `page` template how the one page is structured.
    pub writing: String,
}

/// A template section as a guide writer sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TemplateSectionView {
    /// Catalog key.
    pub key: String,
    /// Title.
    pub title: String,
    /// What it should say.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub prompt: String,
    /// Words or path globs that make it relevant; empty for always.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub when: Vec<String>,
}

/// An adaptive section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SectionChoice {
    /// Catalog key.
    pub key: String,
    /// Title.
    pub title: String,
}

impl From<&TemplateSection> for TemplateSectionView {
    fn from(section: &TemplateSection) -> Self {
        Self {
            key: section.key.clone(),
            title: section.title.clone(),
            prompt: section.prompt.clone(),
            when: section.when.clone(),
        }
    }
}

/// The catalog key of a section kind: `purpose`, `scope`, `reading_order`, or a topic's key.
#[must_use]
pub fn section_key(kind: &SectionKind) -> Option<&str> {
    match kind {
        SectionKind::Purpose => Some(PURPOSE),
        SectionKind::Scope => Some(SCOPE),
        SectionKind::ReadingOrder => Some(READING_ORDER),
        SectionKind::Topic { key } => Some(key),
        _ => None,
    }
}

/// The section kind of a catalog key.
#[must_use]
pub fn kind_of_key(key: &str) -> SectionKind {
    match key {
        PURPOSE => SectionKind::Purpose,
        SCOPE => SectionKind::Scope,
        READING_ORDER => SectionKind::ReadingOrder,
        other => SectionKind::Topic {
            key: other.to_owned(),
        },
    }
}

/// Whether `key` is an adaptive section of the catalog.
#[must_use]
pub fn is_adaptive(key: &str) -> bool {
    ADAPTIVE_SECTIONS
        .iter()
        .any(|(adaptive, _)| *adaptive == key)
}

fn built_in(name: &str) -> Option<ResolvedTemplate> {
    let core = || [PURPOSE, SCOPE, READING_ORDER].map(str::to_owned).to_vec();
    let adaptive = || {
        ADAPTIVE_SECTIONS
            .iter()
            .map(|(key, title)| SectionChoice {
                key: (*key).to_owned(),
                title: (*title).to_owned(),
            })
            .collect()
    };
    Some(match name {
        "default" => ResolvedTemplate {
            writing: HTML_BODY_GUIDANCE.to_owned(),
            name: name.to_owned(),
            required_sections: [
                PURPOSE,
                BEFORE_AFTER,
                HOW_IT_WORKS,
                KEY_CONCEPTS,
                SCOPE,
                READING_ORDER,
            ]
            .map(str::to_owned)
            .to_vec(),
            sections: EXPLAINER_SECTIONS
                .iter()
                .map(|(key, title, prompt, when)| TemplateSectionView {
                    key: (*key).to_owned(),
                    title: (*title).to_owned(),
                    prompt: (*prompt).to_owned(),
                    when: if when.is_empty() {
                        Vec::new()
                    } else {
                        vec![(*when).to_owned()]
                    },
                })
                .collect(),
            adaptive_sections: adaptive(),
        },
        "explain" => ResolvedTemplate {
            writing: HTML_BODY_GUIDANCE.to_owned(),
            name: name.to_owned(),
            required_sections: core(),
            sections: EXPLAIN_SECTIONS
                .iter()
                .map(|(key, title, prompt)| TemplateSectionView {
                    key: (*key).to_owned(),
                    title: (*title).to_owned(),
                    prompt: (*prompt).to_owned(),
                    when: Vec::new(),
                })
                .collect(),
            adaptive_sections: adaptive(),
        },
        "freeform" => ResolvedTemplate {
            writing: HTML_BODY_GUIDANCE.to_owned(),
            name: name.to_owned(),
            required_sections: vec![PURPOSE.to_owned()],
            sections: Vec::new(),
            adaptive_sections: adaptive(),
        },
        "page" => ResolvedTemplate {
            writing: format!("{PAGE_GUIDANCE} {HTML_BODY_GUIDANCE}"),
            name: name.to_owned(),
            required_sections: vec![PAGE.to_owned()],
            sections: vec![TemplateSectionView {
                key: PAGE.to_owned(),
                title: "Guide".to_owned(),
                prompt: "The whole guide as one HTML page (body_format html), its parts \
                         <bc-section> elements."
                    .to_owned(),
                when: Vec::new(),
            }],
            adaptive_sections: Vec::new(),
        },
        _ => return None,
    })
}

/// The template `name`, resolved through its extends chain.
///
/// Without a name it is the configured default (`explain` instead of `default` for a review
/// without a diff). The configuration's `required_sections` apply to the built-in `default`
/// template itself, not to templates that extend it.
///
/// # Errors
///
/// * A message naming the template when it is unknown, extends an unknown template, or its
///   extends chain loops or is longer than eight.
pub fn resolve_template(
    config: &GuideConfig,
    name: Option<&str>,
    without_diff: bool,
) -> Result<ResolvedTemplate, String> {
    let requested = name
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(config.template.as_str());
    let requested = if requested == "default" && without_diff && name.is_none() {
        "explain"
    } else {
        requested
    };
    let mut chain: Vec<(&str, &super::config::TemplateConfig)> = Vec::new();
    let mut current = requested;
    let mut base = loop {
        if let Some(configured) = config.templates.get(current) {
            if chain.iter().any(|(seen, _)| *seen == current) || chain.len() >= MAX_EXTENDS {
                return Err(format!(
                    "the template {requested} extends itself or too many others"
                ));
            }
            chain.push((current, configured));
            current = configured.extends.as_deref().unwrap_or("default");
            continue;
        }
        if let Some(template) = built_in(current) {
            break template;
        }
        let mut known: Vec<String> = BUILT_IN.map(str::to_owned).to_vec();
        known.extend(config.templates.keys().cloned());
        return Err(format!(
            "no guide template is named {current}; templates: {}",
            known.join(", ")
        ));
    };
    if chain.is_empty()
        && base.name == "default"
        && let Some(required) = &config.required_sections
    {
        base.required_sections.clone_from(required);
    }
    for (name, configured) in chain.into_iter().rev() {
        name.clone_into(&mut base.name);
        if let Some(required) = &configured.required_sections {
            base.required_sections.clone_from(required);
        }
        for section in &configured.sections {
            base.sections.retain(|existing| existing.key != section.key);
            base.sections.push(section.into());
        }
    }
    Ok(base)
}

#[cfg(test)]
mod tests {
    use super::super::config::TemplateConfig;
    use super::*;

    #[test]
    fn built_in_templates_require_their_core_sections() {
        let config = GuideConfig::default();
        let default = resolve_template(&config, None, false).expect("default");
        assert_eq!(
            default.required_sections,
            [
                "purpose",
                "before_after",
                "how_it_works",
                "key_concepts",
                "scope",
                "reading_order"
            ],
            "the default guide explains the change before walking through it"
        );
        assert!(
            default
                .sections
                .iter()
                .any(|section| section.key == "layer_map" && section.when == ["stack"]),
            "stacks add a layer map"
        );
        let freeform = resolve_template(&config, Some("freeform"), false).expect("freeform");
        assert_eq!(freeform.required_sections, ["purpose"]);
        assert!(
            default.writing.contains("body_format html") && default.writing.contains("<bc-cite"),
            "every template tells writers when and how to write HTML bodies"
        );
        let page = resolve_template(&config, Some("page"), false).expect("page");
        assert_eq!(page.required_sections, ["page"]);
        assert!(
            page.writing.contains("<bc-section") && page.writing.contains("kind page"),
            "the page template says how the one page is structured: {}",
            page.writing
        );
        assert!(
            page.adaptive_sections.is_empty(),
            "the page holds every topic"
        );
        let explain = resolve_template(&config, None, true).expect("explain");
        assert_eq!(
            explain.name, "explain",
            "a review without a diff is explained"
        );
        assert!(
            explain
                .sections
                .iter()
                .any(|section| section.key == "entry_points")
        );
    }

    #[test]
    fn configured_templates_extend_and_unknown_ones_are_named() {
        let mut config = GuideConfig::default();
        config.templates.insert(
            "security".to_owned(),
            TemplateConfig {
                extends: Some("default".to_owned()),
                required_sections: Some(
                    ["purpose", "scope", "reading_order", "threat_model"]
                        .map(str::to_owned)
                        .to_vec(),
                ),
                sections: vec![TemplateSection {
                    key: "threat_model".to_owned(),
                    title: "Threat model".to_owned(),
                    prompt: "Who can reach the changed code.".to_owned(),
                    when: vec!["auth".to_owned()],
                }],
            },
        );
        config.templates.insert(
            "loop".to_owned(),
            TemplateConfig {
                extends: Some("loop".to_owned()),
                ..TemplateConfig::default()
            },
        );
        let security = resolve_template(&config, Some("security"), false).expect("security");
        assert!(
            security
                .required_sections
                .contains(&"threat_model".to_owned())
        );
        assert_eq!(
            security.sections.last().map(|section| section.key.as_str()),
            Some("threat_model"),
            "a configured section follows the ones it extends"
        );
        assert!(resolve_template(&config, Some("loop"), false).is_err());
        let unknown = resolve_template(&config, Some("nope"), false).expect_err("unknown");
        assert!(unknown.contains("security"), "{unknown}");
    }

    #[test]
    fn templates_ask_for_real_world_problem_plain_language_and_keyboard_interaction() {
        let config = GuideConfig::default();
        for name in BUILT_IN {
            let resolved = resolve_template(&config, Some(name), false).expect(name);
            for required in [
                "real-world problem",
                "everyday question",
                "plain language everywhere",
                "where it first appears",
                "cause and effect",
                "visibly changes the result",
                "keyboard",
            ] {
                assert!(
                    resolved.writing.contains(required),
                    "template {name} writing missing {required:?}"
                );
            }
        }
        let default = resolve_template(&config, Some("default"), false).expect("default");
        let section_prompt = |key: &str| {
            default
                .sections
                .iter()
                .find(|section| section.key == key)
                .unwrap_or_else(|| panic!("missing section {key}"))
                .prompt
                .as_str()
        };

        let before_after = section_prompt(BEFORE_AFTER);
        assert!(
            before_after.contains("plain language") && before_after.contains("<bc-before-after>"),
            "{before_after}"
        );

        let how = section_prompt(HOW_IT_WORKS);
        assert!(how.contains("plain-language"), "{how}");
        assert!(how.contains("cause and effect"), "{how}");
        assert!(how.contains("keyboard"), "{how}");

        let layer_map = section_prompt(LAYER_MAP);
        assert!(
            layer_map.contains("plain language")
                && layer_map.contains("keep <bc-stack-map>")
                && layer_map.contains("keyboard")
                && !layer_map.contains("or clickable map"),
            "{layer_map}"
        );

        let key_concepts = section_prompt(KEY_CONCEPTS);
        assert!(
            key_concepts.contains("plain-language")
                && key_concepts.contains("everyday words")
                && key_concepts.contains("<dl>"),
            "{key_concepts}"
        );
    }
}
