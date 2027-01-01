//! Guide lint: what a writer should fix, reported with every write and check. Lint never
//! refuses a write.
//!
//! * `missing_required`: a section the template requires is absent.
//! * `planned_unwritten`: a planned section is still unwritten (reported once the version is
//!   complete).
//! * `unknown_citation_token`: a body token (or HTML citation element) names no citation of
//!   the guide.
//! * `unknown_body_format`: a body is in a format this version does not know.
//! * `uncited_section`: a written step, topic, findings section or expansion cites nothing.
//! * `boilerplate`: an adaptive section says only that there is nothing to say ("No risks
//!   found"); adaptive sections belong in a guide only with cited evidence.
//! * `missing_visual`: a section that teaches with a picture has none: how it works and a
//!   guide page need a diagram, before → after a comparison (cards, a table or a diagram), a
//!   layer map a stack map, table or diagram, and key concepts a structured glossary.

use super::template::{ResolvedTemplate, is_adaptive, section_key};
use super::write::section_body_ids;
use bcode_code_review_models::{
    Citation, GuideStatus, GuideVersion, Section, SectionKind, SectionState, all_sections,
};
use serde::Serialize;
use std::collections::BTreeMap;

/// Lint items reported at most.
pub const MAX_LINT: usize = 50;

/// One lint item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LintItem {
    /// Machine-readable code.
    pub code: &'static str,
    /// The section, when it is about one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    /// One actionable sentence.
    pub message: String,
}

/// Phrases that make an adaptive section's body boilerplate when it says nothing else.
const BOILERPLATE: [&str; 8] = [
    "no risks",
    "none found",
    "nothing to report",
    "not applicable",
    "n/a",
    "no concerns",
    "no issues",
    "nothing notable",
];

/// Lint `version` against `template`.
#[must_use]
pub fn lint(version: &GuideVersion, template: &ResolvedTemplate) -> Vec<LintItem> {
    let mut items = Vec::new();
    let sections = all_sections(&version.outline);
    for key in &template.required_sections {
        let present = sections
            .iter()
            .any(|section| section_key(&section.kind) == Some(key.as_str()));
        if !present {
            items.push(LintItem {
                code: "missing_required",
                section: None,
                message: format!(
                    "the {} template requires a {key} section; add it with put_section",
                    template.name
                ),
            });
        }
    }
    if version.status == GuideStatus::Complete {
        for section in &sections {
            if section.state == SectionState::Planned {
                items.push(LintItem {
                    code: "planned_unwritten",
                    section: Some(section.id.clone()),
                    message: format!(
                        "{} is planned but not written; write it or remove it",
                        section.id
                    ),
                });
            }
        }
    }
    for section in sections {
        items.extend(lint_section(section, &version.citations));
    }
    items.truncate(MAX_LINT);
    items
}

/// Lint one section against the citations it may use.
#[must_use]
pub fn lint_section(section: &Section, citations: &BTreeMap<String, Citation>) -> Vec<LintItem> {
    let mut items = Vec::new();
    for token in section_body_ids(section) {
        if !citations.contains_key(&token) {
            let cited = if section.body_format.is_html() {
                format!("<bc-cite ref=\"{token}\">")
            } else {
                format!("[[{token}]]")
            };
            items.push(LintItem {
                code: "unknown_citation_token",
                section: Some(section.id.clone()),
                message: format!(
                    "the body of {} cites {cited}, which the guide does not have; cite it in the section's citations or inline",
                    section.id
                ),
            });
        }
    }
    if let bcode_code_review_models::BodyFormat::Unknown(name) = &section.body_format {
        items.push(LintItem {
            code: "unknown_body_format",
            section: Some(section.id.clone()),
            message: format!(
                "{} has a {name} body, which this version shows as plain text; rewrite it as markdown or html",
                section.id
            ),
        });
    }
    if section.state == SectionState::Planned {
        return items;
    }
    items.extend(lint_visual(section));
    let needs_citations = matches!(
        section.kind,
        SectionKind::Step
            | SectionKind::Topic { .. }
            | SectionKind::Findings
            | SectionKind::Expansion
    );
    if needs_citations && section.cited_ids().is_empty() && section_body_ids(section).is_empty() {
        items.push(LintItem {
            code: "uncited_section",
            section: Some(section.id.clone()),
            message: format!(
                "{} cites nothing; cite the lines it is about, with a quote",
                section.id
            ),
        });
    }
    if let SectionKind::Topic { key } = &section.kind
        && is_adaptive(key)
        && section.findings.is_empty()
        && section.cited_ids().is_empty()
    {
        let body = section.body.trim().to_lowercase();
        let short = body.split_whitespace().count() <= 12;
        if body.is_empty() || (short && BOILERPLATE.iter().any(|phrase| body.contains(phrase))) {
            items.push(LintItem {
                code: "boilerplate",
                section: Some(section.id.clone()),
                message: format!(
                    "{} ({key}) says nothing with evidence; remove it, since adaptive sections belong in a guide only with cited evidence",
                    section.id
                ),
            });
        }
    }
    items
}

/// Markers of a diagram in a body: a Mermaid fence or block, a flow or timeline component,
/// or inline SVG, canvas or an image.
const DIAGRAMS: [&str; 10] = [
    "```mermaid",
    "~~~mermaid",
    "class=\"mermaid",
    "<bc-diagram",
    "<bc-flow",
    "<bc-steps",
    "<bc-timeline",
    "<svg",
    "<canvas",
    "<img",
];

/// Markers of a comparison: before/after cards or a table.
const COMPARISONS: [&str; 3] = ["<bc-before-after", "<table", "|---"];

/// Markers of structured terms: a definition list, a table, a component, or a list of bold
/// terms.
const STRUCTURES: [&str; 9] = [
    "<dl",
    "<table",
    "|---",
    "<bc-",
    "- **",
    "* **",
    "<li><strong",
    "<li><b>",
    "<dt",
];

fn mentions(body: &str, markers: &[&str]) -> bool {
    let lower = body
        .to_ascii_lowercase()
        .replace("| ---", "|---")
        .replace("|:--", "|---");
    markers.iter().any(|marker| lower.contains(marker))
}

/// The visual a teaching section is missing, if any.
fn lint_visual(section: &Section) -> Option<LintItem> {
    use super::template::{BEFORE_AFTER, HOW_IT_WORKS, KEY_CONCEPTS, LAYER_MAP, PAGE};
    const FLOW: &str = "<bc-flow><bc-node title=\"Request\">…</bc-node><bc-node title=\"Parser\" edge=\"parses\">…</bc-node></bc-flow>";
    let key = section_key(&section.kind)?;
    let body = &section.body;
    let (missing, fix) = match key {
        HOW_IT_WORKS | PAGE => (
            !mentions(body, &DIAGRAMS),
            format!(
                "add a diagram of the real components and data flow: {FLOW}, or <bc-diagram type=\"mermaid\">flowchart LR …</bc-diagram> (a ```mermaid fence in markdown)"
            ),
        ),
        BEFORE_AFTER => (
            !mentions(body, &DIAGRAMS) && !mentions(body, &COMPARISONS),
            "add before/after cards: <bc-before-after title=\"…\"><bc-before>…</bc-before><bc-after>…</bc-after></bc-before-after> (or a table with a row per behavior)".to_owned(),
        ),
        LAYER_MAP => (
            !mentions(body, &DIAGRAMS) && !mentions(body, &COMPARISONS) && !mentions(body, &["<bc-stack-map"]),
            "add a stack map: <bc-stack-map><bc-layer pr=\"102\" title=\"…\">what it adds</bc-layer>…</bc-stack-map>, bottom layer first".to_owned(),
        ),
        KEY_CONCEPTS => (
            !mentions(body, &STRUCTURES) && !mentions(body, &DIAGRAMS),
            "structure the glossary: <dl><dt>Term</dt><dd>meaning <bc-cite …>…</bc-cite></dd></dl> or a table".to_owned(),
        ),
        _ => return None,
    };
    missing.then(|| LintItem {
        code: "missing_visual",
        section: Some(section.id.clone()),
        message: format!("{} ({key}) has no visual; {fix}", section.id),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guide::config::GuideConfig;
    use crate::guide::template::resolve_template;
    use bcode_code_review_models::{GuideOrigin, REVIEW_GUIDE_SCHEMA_VERSION};

    fn section(id: &str, kind: SectionKind, body: &str, citations: &[&str]) -> Section {
        Section {
            id: id.to_owned(),
            kind,
            title: id.to_owned(),
            body: body.to_owned(),
            findings: Vec::new(),
            citations: citations.iter().map(|id| (*id).to_owned()).collect(),
            children: Vec::new(),
            state: SectionState::Written,
            refreshed_from: None,
            body_format: bcode_code_review_models::BodyFormat::Markdown,
            parts: Vec::new(),
            checks: Vec::new(),
        }
    }

    #[test]
    fn missing_sections_tokens_citations_and_boilerplate_are_linted() {
        let version = GuideVersion {
            guide_id: "g".to_owned(),
            version: 1,
            schema_version: REVIEW_GUIDE_SCHEMA_VERSION,
            heads: BTreeMap::new(),
            based_on: None,
            origin: GuideOrigin::default(),
            status: GuideStatus::Generating,
            generation: None,
            outline: vec![
                section("s1", SectionKind::Purpose, "Adds a budget [[c9]].", &[]),
                section("s2", SectionKind::Step, "Unsupported.", &[]),
                section(
                    "s3",
                    SectionKind::Topic {
                        key: "risks".to_owned(),
                    },
                    "No risks found.",
                    &[],
                ),
            ],
            citations: BTreeMap::new(),
            retired_sections: Vec::new(),
            created_at_ms: 0,
            updated_at_ms: 0,
        };
        let template = resolve_template(&GuideConfig::default(), None, false).expect("template");
        let items = lint(&version, &template);
        let codes: Vec<(&str, Option<&str>)> = items
            .iter()
            .map(|item| (item.code, item.section.as_deref()))
            .collect();
        assert!(codes.contains(&("missing_required", None)));
        assert!(codes.contains(&("unknown_citation_token", Some("s1"))));
        assert!(codes.contains(&("uncited_section", Some("s2"))));
        assert!(codes.contains(&("boilerplate", Some("s3"))));
        assert!(
            !codes.contains(&("uncited_section", Some("s1"))),
            "purpose may cite nothing"
        );
    }

    #[test]
    fn teaching_sections_without_a_visual_are_told_what_to_add() {
        let topic = |id: &str, key: &str, body: &str| {
            section(
                id,
                SectionKind::Topic {
                    key: key.to_owned(),
                },
                body,
                &["c1"],
            )
        };
        let missing = |section: &Section| {
            lint_section(section, &BTreeMap::new())
                .into_iter()
                .find(|item| item.code == "missing_visual")
        };
        let prose =
            missing(&topic("s3", "how_it_works", "The parser reads rows.")).expect("prose only");
        assert!(prose.message.contains("<bc-flow>"), "{}", prose.message);
        for body in [
            "```mermaid\nflowchart LR\nA-->B\n```",
            "<bc-flow><bc-node>a</bc-node></bc-flow>",
            "<pre class=\"mermaid\">graph TD</pre>",
        ] {
            assert!(
                missing(&topic("s3", "how_it_works", body)).is_none(),
                "{body}"
            );
        }
        assert!(missing(&topic("s2", "before_after", "It used to fail.")).is_some());
        assert!(
            missing(&topic(
                "s2",
                "before_after",
                "| a | b |\n|---|---|\n| x | y |"
            ))
            .is_none()
        );
        assert!(missing(&topic("s4", "layer_map", "<bc-stack-map></bc-stack-map>")).is_none());
        assert!(missing(&topic("s5", "key_concepts", "Words.")).is_some());
        assert!(
            missing(&topic(
                "s5",
                "key_concepts",
                "<dl><dt>A</dt><dd>b</dd></dl>"
            ))
            .is_none()
        );
        assert!(
            missing(&topic("s9", "risks", "Prose.")).is_none(),
            "only teaching sections"
        );
        let mut planned = topic("s3", "how_it_works", "");
        planned.state = SectionState::Planned;
        assert!(
            missing(&planned).is_none(),
            "planned sections are not linted yet"
        );
    }

    #[test]
    fn layer_map_interactive_controls_keep_stack_map_to_pass_visual_lint() {
        let mut citations = BTreeMap::new();
        citations.insert(
            "c1".to_owned(),
            Citation {
                id: "c1".to_owned(),
                source_id: Some("layer-1".to_owned()),
                path: "src/lib.rs".to_owned(),
                side: bcode_code_review_models::ReviewLineSide::New,
                lines: bcode_code_review_models::ReviewLineInterval { start: 1, end: 3 },
                revision: bcode_code_review_models::RevisionRef::commit("abc1234"),
                blob_oid: None,
                quote_hash: String::new(),
                excerpt: "fn parse()".to_owned(),
                relation: bcode_code_review_models::CitationRelation::Changed,
                verification: bcode_code_review_models::Verification::Verified {
                    at_ms: 1,
                    adjusted_from: None,
                },
            },
        );
        let mut buttons_only = section(
            "s4",
            SectionKind::Topic {
                key: "layer_map".to_owned(),
            },
            "<button onclick=\"show(1)\">PR #101</button><p id=\"out\">Layer detail</p>\
             <bc-cite ref=\"c1\">parse</bc-cite>",
            &["c1"],
        );
        buttons_only.body_format = bcode_code_review_models::BodyFormat::Html;
        assert!(
            lint_section(&buttons_only, &citations)
                .iter()
                .any(|item| item.code == "missing_visual"),
            "bare interactive buttons without <bc-stack-map> trigger missing_visual"
        );

        let mut stack_map_with_controls = section(
            "s4",
            SectionKind::Topic {
                key: "layer_map".to_owned(),
            },
            "<bc-stack-map><bc-layer pr=\"101\" title=\"Check the source\">Tells empty from failed \
             <bc-cite ref=\"c1\">parse</bc-cite></bc-layer></bc-stack-map>\
             <button onclick=\"document.getElementById('out').textContent='Stopped before saving';\">\
             Simulate site timeout</button><p id=\"out\">Saved zero reports</p>",
            &["c1"],
        );
        stack_map_with_controls.body_format = bcode_code_review_models::BodyFormat::Html;
        assert_eq!(
            lint_section(&stack_map_with_controls, &citations),
            Vec::<LintItem>::new(),
            "keeping <bc-stack-map> alongside interactive controls passes visual lint cleanly"
        );
    }
}
