//! `feedback.report`, for agents to report their own friction with an application, and the
//! tools the intake agent uses to settle reports: `feedback.adjudicate`, `feedback.merge`,
//! `feedback.unmerge` and `feedback.detach_occurrence`.
//!
//! A report never waits for deduplication and never asks the reporting agent to judge
//! duplicates: it is saved, settled by the deterministic filter where it is confident, and
//! otherwise left for the intake agent. A report that would create an item over a cap is held.

use std::path::{Path, PathBuf};

use bcode_feedback_models::{
    Actor, AdjudicateReportRequest, AdjudicationDecision, AgentReport, DetachOccurrenceRequest,
    FeedbackId, FeedbackItem, MergeFeedbackRequest, ReportFeedbackRequest, ReportId, Reporter,
    ReporterKind, UnmergeFeedbackRequest,
};
use bcode_plugin_sdk::ProductInvocationContext;
use bcode_tool::{ToolDefinition, ToolInvocationRequest, ToolPreparationRequest};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Feedback;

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    working_directory: Option<String>,
}

/// The calling session, model, agent profile and working directory, from the preparation host
/// context. Missing or unknown context leaves fields absent; a report is never refused for lack
/// of it.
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
        if entry.schema == WORKSPACE_CONTEXT {
            if descriptor.session_id.is_none() {
                descriptor.session_id = field("workspace_id");
            }
            if descriptor.working_directory.is_none() {
                descriptor.working_directory = field("working_directory");
            }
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

/// Resolve a short, secret-free repository label (such as `owner/repo` or directory name) from
/// `working_directory` by inspecting `.git/config` if present.
#[must_use]
pub fn resolve_repository(working_directory: Option<&str>) -> Option<String> {
    let dir = Path::new(working_directory?.trim());
    if dir.as_os_str().is_empty() {
        return None;
    }
    if let Some((git_dir, repo_root)) = find_git_dir(dir) {
        if let Ok(config_text) = std::fs::read_to_string(git_dir.join("config"))
            && let Some(url) = extract_origin_url(&config_text)
            && let Some(repo) = normalize_repo_url(&url)
        {
            return Some(repo);
        }
        return repo_root
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
    }
    dir.file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn find_git_dir(start: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut current = start;
    for _ in 0..16 {
        let dot_git = current.join(".git");
        if dot_git.is_dir() {
            return Some((dot_git, current.to_owned()));
        }
        if dot_git.is_file()
            && let Ok(contents) = std::fs::read_to_string(&dot_git)
            && let Some(gitdir) = contents.trim().strip_prefix("gitdir:")
        {
            let gitdir = gitdir.trim();
            let resolved = if Path::new(gitdir).is_absolute() {
                PathBuf::from(gitdir)
            } else {
                current.join(gitdir)
            };
            // Worktree gitdir points to `.git/worktrees/<name>`; commondir points to main `.git`.
            if let Ok(common) = std::fs::read_to_string(resolved.join("commondir")) {
                let common = resolved.join(common.trim());
                if common.is_dir() {
                    return Some((common, current.to_owned()));
                }
            }
            return Some((resolved, current.to_owned()));
        }
        current = current.parent()?;
    }
    None
}

fn extract_origin_url(config: &str) -> Option<String> {
    let mut in_origin = false;
    for line in config.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_origin = trimmed.eq_ignore_ascii_case("[remote \"origin\"]");
            continue;
        }
        if in_origin
            && let Some((key, value)) = trimmed.split_once('=')
            && key.trim().eq_ignore_ascii_case("url")
        {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
    }
    None
}

/// Normalize a git remote URL to `owner/repo` (or safe path), stripping embedded credentials,
/// query strings, fragments, and `.git` suffix so signed remote URLs never leak tokens into
/// shared feedback provenance.
#[must_use]
pub fn normalize_repo_url(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Drop any fragment (`#...`) and query string (`?...`) before inspecting authority/path so
    // signed remote URLs never persist query tokens or fragments.
    let without_fragment = trimmed.split_once('#').map_or(trimmed, |(head, _)| head);
    let without_query = without_fragment
        .split_once('?')
        .map_or(without_fragment, |(head, _)| head);
    let path = if let Some((scheme, rest)) = without_query.split_once("://") {
        if scheme.is_empty()
            || !scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        {
            return None;
        }
        // Authority ends at the first `/`; strip any `user:pass@` within the authority only.
        let (authority, path) = rest.split_once('/')?;
        let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        if host.is_empty() {
            return None;
        }
        path
    } else if let Some((host_part, path)) = without_query.split_once(':') {
        // SCP-like syntax: `[user@]host:owner/repo[.git]`.
        let host = host_part.rsplit_once('@').map_or(host_part, |(_, h)| h);
        if host.is_empty() || host.contains('/') {
            return None;
        }
        path
    } else {
        without_query
    };
    let clean = path.trim_matches('/');
    let clean = clean
        .strip_suffix(".git")
        .unwrap_or(clean)
        .trim_matches('/');
    if clean.is_empty()
        || clean.contains('?')
        || clean.contains('#')
        || clean.contains('@')
        || clean.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    Some(clean.to_owned())
}

/// Run one reporting or settling tool. `None` when `request` names another tool.
pub fn run(
    feedback: &Feedback,
    context: &ProductInvocationContext,
    request: &ToolInvocationRequest,
    now: u64,
) -> Option<Result<String, String>> {
    let arguments = request.arguments.clone();
    let result = match request.name.as_str() {
        REPORT => report(
            feedback,
            context,
            arguments,
            &request.preparation_descriptor,
        ),
        ADJUDICATE => adjudicate(feedback, context, arguments, now),
        MERGE => parse::<MergeArgs>(arguments).and_then(|args| {
            let req = MergeFeedbackRequest {
                survivor: parse_id(&args.survivor)?,
                loser: parse_id(&args.loser)?,
                reasoning: args.reasoning,
            };
            item_json(feedback.merge_as(context, &req, Actor::Agent, now))
        }),
        UNMERGE => parse::<UnmergeArgs>(arguments).and_then(|args| {
            let req = UnmergeFeedbackRequest {
                item: parse_id(&args.id)?,
                reason: args.reason,
            };
            item_json(feedback.unmerge_as(context, &req, Actor::Agent, now))
        }),
        DETACH_OCCURRENCE => parse::<DetachArgs>(arguments).and_then(|args| {
            let req = DetachOccurrenceRequest {
                item: parse_id(&args.id)?,
                occurrence: args.occurrence,
                reason: args.reason,
            };
            item_json(feedback.detach_occurrence_as(context, &req, Actor::Agent, now))
        }),
        _ => return None,
    };
    Some(result)
}

fn report(
    feedback: &Feedback,
    context: &ProductInvocationContext,
    arguments: Value,
    descriptor: &Value,
) -> Result<String, String> {
    let args: ReportArgs = parse(arguments)?;
    let ctx: ReporterDescriptor = if descriptor.is_null() {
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
            session_id: ctx.session_id,
            model: ctx.model,
            profile: ctx.profile,
            app_version: Some(APP_VERSION.into()),
            machine: None,
            collected_by: None,
            repository: resolve_repository(ctx.working_directory.as_deref()),
        },
        delivery_id: None,
        transcript: None,
        reported_at_ms: None,
        imported: false,
        target_origin: None,
        destination_unknown: false,
        session_authority: None,
    };
    let receipt = feedback
        .file_report(context, request)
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
    feedback: &Feedback,
    context: &ProductInvocationContext,
    arguments: Value,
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
    let receipt = feedback
        .adjudicate(
            context,
            &AdjudicateReportRequest {
                report: args
                    .report
                    .parse::<ReportId>()
                    .map_err(|error| error.to_string())?,
                decision,
                reasoning: args.reasoning,
            },
            now,
        )
        .map_err(|error| error.to_string())?;
    serde_json::to_string(&receipt).map_err(|error| error.to_string())
}

fn item_json(result: bmux_plugin_sdk::author::Result<FeedbackItem>) -> Result<String, String> {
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
