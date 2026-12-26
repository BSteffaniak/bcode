//! `feedback.report`, for agents to report their own friction with an application, and the
//! tools the intake agent uses to settle reports: `feedback.adjudicate`, `feedback.merge`,
//! `feedback.unmerge` and `feedback.detach_occurrence`.
//!
//! A report never waits for deduplication and never asks the reporting agent to judge
//! duplicates: it is saved, settled by the deterministic filter where it is confident, and
//! otherwise left for the intake agent. A report that would create an item over a cap is held.

use bcode_feedback::FeedbackStore;
use bcode_feedback_models::{
    Actor, AdjudicateReportRequest, AdjudicationDecision, AgentReport, DetachOccurrenceRequest,
    FeedbackId, MergeFeedbackRequest, ReportFeedbackRequest, ReportId, ReportPolicy, Reporter,
    ReporterKind, UnmergeFeedbackRequest,
};
use bcode_tool::{ToolDefinition, ToolInvocationRequest, ToolPreparationRequest};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const REPORT: &str = "feedback.report";
pub const ADJUDICATE: &str = "feedback.adjudicate";
pub const MERGE: &str = "feedback.merge";
pub const UNMERGE: &str = "feedback.unmerge";
pub const DETACH_OCCURRENCE: &str = "feedback.detach_occurrence";
/// Every tool this module runs.
pub const NAMES: [&str; 5] = [REPORT, ADJUDICATE, MERGE, UNMERGE, DETACH_OCCURRENCE];

/// Host context naming the session a tool runs in.
const WORKSPACE_CONTEXT: &str = bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA;
/// Host context naming the session's agent profile and model.
const SESSION_RUNTIME_CONTEXT: &str = bcode_tool::TOOL_SESSION_RUNTIME_CONTEXT_SCHEMA;
/// Version of this application, recorded on reports.
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// What preparation learned about the calling session, passed back at invocation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReporterDescriptor {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    profile: Option<String>,
}

/// The calling session, model and agent profile, from the preparation host context. Missing
/// or unknown context leaves fields absent; a report is never refused for lack of it.
#[must_use]
pub fn reporter_descriptor(request: &ToolPreparationRequest) -> ReporterDescriptor {
    let mut descriptor = ReporterDescriptor::default();
    for entry in &request.host_context {
        let field = |name: &str| {
            entry
                .payload
                .get(name)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        if entry.schema == WORKSPACE_CONTEXT && descriptor.session_id.is_none() {
            descriptor.session_id = field("workspace_id");
        } else if entry.schema == SESSION_RUNTIME_CONTEXT && entry.schema_version == 1 {
            if let Some(session) = field("session_id") {
                descriptor.session_id = Some(session);
            }
            descriptor.profile = field("agent_id");
            descriptor.model = match (field("provider_plugin_id"), field("model_id")) {
                (Some(provider), Some(model)) => Some(format!("{provider}/{model}")),
                (None, Some(model)) => Some(model),
                _ => None,
            };
        }
    }
    descriptor
}

/// Run one reporting or settling tool. `None` when `request` names another tool.
pub fn run(
    store: &FeedbackStore,
    request: &ToolInvocationRequest,
    policy: &ReportPolicy,
    now: u64,
) -> Option<Result<String, String>> {
    let arguments = request.arguments.clone();
    let result = match request.name.as_str() {
        REPORT => report(
            store,
            arguments,
            &request.preparation_descriptor,
            policy,
            now,
        ),
        ADJUDICATE => adjudicate(store, arguments, policy, now),
        MERGE => parse::<MergeArgs>(arguments).and_then(|args| {
            item_json(store.merge(
                &MergeFeedbackRequest {
                    survivor: parse_id(&args.survivor)?,
                    loser: parse_id(&args.loser)?,
                    reasoning: args.reasoning,
                },
                Actor::Agent,
                now,
            ))
        }),
        UNMERGE => parse::<UnmergeArgs>(arguments).and_then(|args| {
            item_json(store.unmerge(
                &UnmergeFeedbackRequest {
                    item: parse_id(&args.id)?,
                    reason: args.reason,
                },
                Actor::Agent,
                now,
            ))
        }),
        DETACH_OCCURRENCE => parse::<DetachArgs>(arguments).and_then(|args| {
            item_json(store.detach_occurrence(
                &DetachOccurrenceRequest {
                    item: parse_id(&args.id)?,
                    occurrence: args.occurrence,
                    reason: args.reason,
                },
                Actor::Agent,
                policy,
                now,
            ))
        }),
        _ => return None,
    };
    Some(result)
}

fn report(
    store: &FeedbackStore,
    arguments: Value,
    descriptor: &Value,
    policy: &ReportPolicy,
    now: u64,
) -> Result<String, String> {
    let args: ReportArgs = parse(arguments)?;
    let context: ReporterDescriptor = if descriptor.is_null() {
        ReporterDescriptor::default()
    } else {
        serde_json::from_value(descriptor.clone()).unwrap_or_default()
    };
    let request = ReportFeedbackRequest {
        report: AgentReport {
            app: args.app.unwrap_or_else(|| "bcode".into()),
            title: args.title,
            what_happened: args.what_happened,
            expected: args.expected,
            impact: args.impact,
            evidence: args.evidence,
            area: args.area,
            fingerprint: args.fingerprint,
        },
        reporter: Reporter {
            kind: ReporterKind::Agent,
            session_id: context.session_id,
            model: context.model,
            profile: context.profile,
            app_version: Some(APP_VERSION.into()),
        },
    };
    let receipt = store
        .report(&request, policy, now)
        .map_err(|error| error.to_string())?;
    serde_json::to_string(&json!({
        "report": receipt.report,
        "state": receipt.state,
        "item": receipt.item,
        "message": receipt.message,
    }))
    .map_err(|error| error.to_string())
}

fn adjudicate(
    store: &FeedbackStore,
    arguments: Value,
    policy: &ReportPolicy,
    now: u64,
) -> Result<String, String> {
    let args: AdjudicateArgs = parse(arguments)?;
    let decision = match args.decision.as_str() {
        "attach" => AdjudicationDecision::Attach {
            item: parse_id(
                args.item
                    .as_deref()
                    .ok_or("attach needs the item it duplicates")?,
            )?,
        },
        "new" => AdjudicationDecision::New,
        "related" => AdjudicationDecision::Related {
            items: args
                .related
                .iter()
                .map(|id| parse_id(id))
                .collect::<Result<_, _>>()?,
        },
        other => {
            return Err(format!(
                "unknown decision {other:?}; use attach, new or related"
            ));
        }
    };
    let receipt = store
        .adjudicate(
            &AdjudicateReportRequest {
                report: args
                    .report
                    .parse::<ReportId>()
                    .map_err(|error| error.to_string())?,
                decision,
                reasoning: args.reasoning,
            },
            policy,
            now,
        )
        .map_err(|error| error.to_string())?;
    serde_json::to_string(&receipt).map_err(|error| error.to_string())
}

fn item_json(
    result: Result<bcode_feedback_models::FeedbackItem, bcode_feedback::FeedbackStoreError>,
) -> Result<String, String> {
    let item = result.map_err(|error| error.to_string())?;
    serde_json::to_string(&item.redacted()).map_err(|error| error.to_string())
}

fn parse<T: for<'de> Deserialize<'de>>(arguments: Value) -> Result<T, String> {
    serde_json::from_value(arguments).map_err(|error| format!("invalid arguments: {error}"))
}

fn parse_id(id: &str) -> Result<FeedbackId, String> {
    id.parse()
        .map_err(|error: bcode_feedback_models::FeedbackValidationError| error.to_string())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReportArgs {
    app: Option<String>,
    title: String,
    what_happened: String,
    expected: Option<String>,
    impact: Option<String>,
    evidence: Option<String>,
    area: Option<String>,
    fingerprint: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AdjudicateArgs {
    report: String,
    decision: String,
    item: Option<String>,
    #[serde(default)]
    related: Vec<String>,
    reasoning: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MergeArgs {
    survivor: String,
    loser: String,
    reasoning: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UnmergeArgs {
    id: String,
    reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DetachArgs {
    id: String,
    occurrence: u64,
    reason: Option<String>,
}

/// The system-prompt guidance for `feedback.report`.
const PROMPT_GUIDANCE: &str = "\
When bcode itself gets in your way, call feedback.report once and carry on with the task; it \
returns at once and needs no follow-up. Report when instructions or docs mention a tool or \
capability you were not given, a tool fails in a way that looks like a bcode bug, tool output is \
confusing, truncated or misleading, you had to repeat a workaround, or permissions blocked you. \
Do not report problems in the user's own code, provider or network outages, or anything the \
person said (feedback.record is for their words). Never include secrets; quote user code only as \
a minimal snippet.";

/// Sections the feedback plugin adds to a turn's system prompt: guidance for `feedback.report`
/// when the turn offers it and agent reports are on, otherwise nothing.
#[must_use]
pub fn prompt_sections(
    request: &bcode_plugin_sdk::prompt_contribution::PromptContributionRequest,
    agent_reports_on: bool,
) -> Vec<bcode_plugin_sdk::prompt_contribution::PromptSection> {
    if !agent_reports_on || !request.offers(REPORT) {
        return Vec::new();
    }
    vec![bcode_plugin_sdk::prompt_contribution::PromptSection::new(
        "Reporting problems with bcode",
        PROMPT_GUIDANCE,
    )]
}

/// `feedback.report`'s description: when to report, what not to report, and the rules.
const REPORT_DESCRIPTION: &str = "\
Report friction you yourself hit with this application (bcode, or the host app embedding you). \
It is saved at once and returns immediately; deduplication happens later, so never check for \
duplicates first, never wait, and keep working on the task.
Report when: instructions or docs mention a tool or capability you were not given; a tool fails \
in a way that looks like an application bug; tool output is confusing, truncated or misleading; \
you had to repeat a workaround; permissions got in the way.
Do not report: problems in the user's own code, provider or network outages, or anything the \
person said (use feedback.record for their words).
Never include secrets; include user code only as a minimal snippet. Give a fingerprint such as \
tool_unavailable:<tool>, tool_error:<tool>, schema_rejected:<tool>, docs_mismatch:<topic>, \
output_truncated:<tool>, permission_friction:<tool>, confusing_output:<tool> or \
workaround:<topic> when one fits.";

/// Definitions of the reporting tool and the settling tools.
pub fn definitions(id: &Value, include_report: bool) -> Vec<ToolDefinition> {
    let mut definitions = Vec::new();
    if include_report {
        definitions.push(crate::tools::tool(
            REPORT,
            REPORT_DESCRIPTION,
            &json!({
                "app": {"type": "string", "pattern": "^[a-z0-9._-]{1,64}$", "description": "Application it is about; bcode when omitted"},
                "title": {"type": "string", "maxLength": 200, "description": "One line"},
                "what_happened": {"type": "string", "maxLength": 4096},
                "expected": {"type": "string", "maxLength": 4096},
                "impact": {"type": "string", "maxLength": 4096, "description": "How it affected your task"},
                "evidence": {"type": "string", "maxLength": 4096, "description": "Error text or a minimal snippet; no secrets"},
                "area": {"type": "string", "maxLength": 128, "description": "Such as tools, permissions, docs or tui"},
                "fingerprint": {"type": "string", "maxLength": 200, "description": "kind:subject, such as tool_unavailable:page_create"}
            }),
            &["title", "what_happened"],
        ));
    }
    let report = json!({"type": "string", "description": "Report id, such as r-17"});
    definitions.extend([
        crate::tools::tool(
            ADJUDICATE,
            "Settle a report waiting for a decision: attach it as an occurrence of an existing \
             item when it is the same problem, file it as a new item, or file it as a new item \
             related to others. When unsure, keep it separate (new or related). Your reasoning \
             is recorded on the item.",
            &json!({
                "report": report,
                "decision": {"enum": ["attach", "new", "related"]},
                "item": {"type": "string", "description": "For attach: the item it duplicates, such as fb-12"},
                "related": {"type": "array", "items": id, "maxItems": 8, "description": "For related: the related items"},
                "reasoning": {"type": "string", "maxLength": 4096}
            }),
            &["report", "decision", "reasoning"],
        ),
        crate::tools::tool(
            MERGE,
            "Merge an item into another that reports the same problem: its occurrences and notes \
             move to the survivor and it is hidden from lists. feedback.unmerge undoes it.",
            &json!({
                "survivor": id,
                "loser": id,
                "reasoning": {"type": "string", "maxLength": 4096}
            }),
            &["survivor", "loser", "reasoning"],
        ),
        crate::tools::tool(
            UNMERGE,
            "Undo the merge of an item, moving its occurrences and notes back.",
            &json!({"id": id, "reason": {"type": "string", "maxLength": 4096}}),
            &["id"],
        ),
        crate::tools::tool(
            DETACH_OCCURRENCE,
            "Detach an occurrence that was matched to the wrong item; its report goes back for a \
             decision and reports like it stop matching this item.",
            &json!({
                "id": id,
                "occurrence": {"type": "integer", "minimum": 1},
                "reason": {"type": "string", "maxLength": 4096}
            }),
            &["id", "occurrence"],
        ),
    ]);
    definitions
}

#[cfg(test)]
mod tests {
    use bcode_plugin_sdk::prompt_contribution::PromptContributionRequest;

    use super::{REPORT, prompt_sections};

    fn request(tools: &[&str]) -> PromptContributionRequest {
        PromptContributionRequest {
            session_id: "s".into(),
            agent_id: Some("build".into()),
            offered_tools: tools.iter().map(|tool| (*tool).to_owned()).collect(),
            working_directory: None,
            ..Default::default()
        }
    }

    #[test]
    fn guidance_is_offered_only_with_the_tool_and_while_reports_are_on() {
        let sections = prompt_sections(&request(&[REPORT, "shell.run"]), true);
        assert_eq!(sections.len(), 1);
        assert!(sections[0].is_within_bounds());
        assert!(sections[0].text.contains("feedback.report"));
        assert_eq!(prompt_sections(&request(&["shell.run"]), true), Vec::new());
        assert_eq!(prompt_sections(&request(&[REPORT]), false), Vec::new());
    }
}
