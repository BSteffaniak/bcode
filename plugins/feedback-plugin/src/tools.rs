//! `feedback.*` model tools. Every tool acts as an agent ([`Actor::Agent`], or an agent
//! reporter for `feedback.report`), except `feedback.record`, whose items count as the
//! person's. Those that return whole items redact them.

use std::collections::BTreeSet;

use bcode_feedback_models::{
    Actor, AttachFeedbackRequest, Facet, FeedbackId, FeedbackItem, FeedbackQuery, FeedbackStatus,
    LinkFeedbackRequest, LinkKind, MAX_PAGE_LIMIT, NoteFeedbackRequest, RecordFeedbackRequest,
    ReportId, SetFeedbackStatusRequest, Severity, Triage, TriageFeedbackRequest, TriageState,
};
use bcode_plugin_sdk::prelude::*;
use bcode_plugin_sdk::{ToolPolicyOperation, ToolPolicyPreparation};
use bcode_tool::{
    ToolDefinition, ToolDiscoveryPolicy, ToolInvocationRequest, ToolInvocationResponse, ToolList,
    ToolPreparationRequest, ToolPreparationResponse,
};
use bmux_plugin_sdk::author;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Feedback, now_ms, reporting};

const SEARCH: &str = "feedback.search";
const GET: &str = "feedback.get";
const RECORD: &str = "feedback.record";
const TRIAGE: &str = "feedback.triage";
const SET_STATUS: &str = "feedback.set_status";
const LINK: &str = "feedback.link";
const NOTE: &str = "feedback.note";
const ATTACH: &str = "feedback.attach";

/// Tools that only read the store.
const READ_ONLY: [&str; 2] = [SEARCH, GET];

/// Plugin configuration key that, set to `"disabled"`, stops agents resolving feedback.
const AGENT_RESOLUTION_KEY: &str = "agent_resolution";

/// Whether configuration stops agents resolving feedback.
pub fn agent_resolution_disabled(context: &ProductInvocationContext) -> bool {
    context
        .config
        .config
        .get(AGENT_RESOLUTION_KEY)
        .and_then(Value::as_str)
        == Some("disabled")
}

/// The tools offered under `context`'s configuration.
pub fn list(context: &ProductInvocationContext) -> ToolList {
    ToolList::with_runtime_stable_discovery(definitions_for(context), |definition| {
        let mut capabilities = Vec::new();
        if definition.name == reporting::REPORT {
            capabilities.push(bcode_tool::ALWAYS_LOAD_CAPABILITY.to_owned());
        }
        ToolDiscoveryPolicy {
            version: 1,
            read_only: READ_ONLY.contains(&definition.name.as_str()),
            capabilities,
        }
    })
}

/// The policy of one call; `feedback.report`'s descriptor carries who reports.
pub fn prepare(
    context: &ProductInvocationContext,
    request: &ToolPreparationRequest,
) -> author::Result<ToolPreparationResponse> {
    prepare_tool(request, definitions_for(context), |request, definition| {
        if READ_ONLY.contains(&definition.name.as_str()) {
            return Ok(ToolPolicyPreparation::new(
                false,
                ToolPolicyOperation::ReadOnly,
            ));
        }
        let preparation = ToolPolicyPreparation::new(true, ToolPolicyOperation::Mutating);
        if definition.name == reporting::REPORT {
            let descriptor = serde_json::to_value(reporting::reporter_descriptor(request))
                .map_err(|error| error.to_string())?;
            return Ok(preparation.with_descriptor(descriptor));
        }
        Ok(preparation)
    })
    .map_err(author::Error::from)
}

/// Run one tool; a refusal is an error result for the model.
pub fn invoke(
    feedback: &Feedback,
    context: &ProductInvocationContext,
    request: &ToolInvocationRequest,
) -> ToolInvocationResponse {
    let result = run_reporting(feedback, request, context)
        .unwrap_or_else(|| run(feedback, request, agent_resolution_disabled(context)));
    ToolInvocationResponse {
        is_error: result.is_err(),
        output: result.unwrap_or_else(|error| error),
        content: Vec::new(),
        full_output: None,
        result: None,
    }
}

/// Run a reporting or settling tool; `None` for the other feedback tools.
fn run_reporting(
    feedback: &Feedback,
    request: &ToolInvocationRequest,
    context: &ProductInvocationContext,
) -> Option<Result<String, String>> {
    if !reporting::NAMES.contains(&request.name.as_str()) {
        return None;
    }
    if request.name == reporting::REPORT
        && let Err(message) = crate::policy::check_reports_enabled(
            context,
            bcode_feedback_models::ReporterKind::Agent,
        )
    {
        return Some(Err(message));
    }
    let policy = feedback.policy(context).policy;
    let store = match feedback.store() {
        Ok(store) => store,
        Err(error) => return Some(Err(error.to_string())),
    };
    reporting::run(&store, request, &policy, now_ms())
}

/// The tools offered under `context`'s configuration: `feedback.report` only while agent
/// reports are on.
fn definitions_for(context: &ProductInvocationContext) -> Vec<ToolDefinition> {
    let include_report =
        !crate::policy::switched_off(context, bcode_feedback_models::AGENT_REPORTS_CONFIG_KEY);
    let mut definitions = definitions();
    let id = json!({"type": "string", "description": "Feedback id, such as fb-12"});
    definitions.extend(reporting::definitions(&id, include_report));
    definitions
}

fn run(
    feedback: &Feedback,
    request: &ToolInvocationRequest,
    agent_resolution_disabled: bool,
) -> Result<String, String> {
    let now = now_ms();
    let store = feedback.store().map_err(|error| error.to_string())?;
    let arguments = request.arguments.clone();
    let item = match request.name.as_str() {
        SEARCH => {
            let args: SearchArgs = parse(arguments)?;
            let query = args.into_query()?;
            let page = store.list(&query).map_err(|error| error.to_string())?;
            return crate::search::render(&query, &page);
        }
        GET => {
            let args: IdArgs = parse(arguments)?;
            // The intake agent decides reports, whose text its turn may have to cut.
            if let Ok(report) = args.id.parse::<ReportId>()
                && args.id.starts_with(['r', 'R'])
            {
                let report = store
                    .stored_report(report)
                    .map_err(|error| error.to_string())?;
                return to_json(&report);
            }
            store.get(parse_id(&args.id)?)
        }
        RECORD => {
            let args: RecordArgs = parse(arguments)?;
            store.record(
                &RecordFeedbackRequest {
                    app: args.app,
                    text: args.text,
                    facets: args
                        .facets
                        .into_iter()
                        .map(|facet| Facet::new(facet.key, facet.value))
                        .collect(),
                },
                now,
            )
        }
        TRIAGE => {
            let args: TriageArgs = parse(arguments)?;
            store.triage(
                &TriageFeedbackRequest {
                    id: parse_id(&args.id)?,
                    triage: Triage {
                        title: args.title,
                        summary: args.summary,
                        category: args.category,
                        severity: args.severity,
                        tags: args.tags,
                        open_questions: args.open_questions,
                    },
                },
                now,
            )
        }
        SET_STATUS => {
            let args: StatusArgs = parse(arguments)?;
            if agent_resolution_disabled && args.status == FeedbackStatus::AgentResolved {
                return Err(
                    "agent resolution is disabled by configuration; record a note instead".into(),
                );
            }
            store.set_status(
                &SetFeedbackStatusRequest {
                    id: parse_id(&args.id)?,
                    status: args.status,
                    actor: Actor::Agent,
                    note: args.note,
                    session_id: args.session_id,
                    commits: args.commits,
                },
                now,
            )
        }
        LINK => {
            let args: LinkArgs = parse(arguments)?;
            store.link_as(
                &LinkFeedbackRequest {
                    from: parse_id(&args.from)?,
                    to: parse_id(&args.to)?,
                    kind: args.kind,
                },
                Actor::Agent,
                now,
            )
        }
        NOTE | ATTACH => curate(&store, request.name.as_str(), arguments, now)?,
        other => return Err(format!("unknown feedback tool {other}")),
    }
    .map_err(|error| error.to_string())?;
    to_json(&item.redacted())
}

/// The tools that add to an item's record: notes and attachments, as the agent.
fn curate(
    store: &bcode_feedback::FeedbackStore,
    name: &str,
    arguments: Value,
    now: u64,
) -> Result<Result<FeedbackItem, bcode_feedback::FeedbackStoreError>, String> {
    Ok(match name {
        NOTE => {
            let args: NoteArgs = parse(arguments)?;
            store.note(
                &NoteFeedbackRequest {
                    id: parse_id(&args.id)?,
                    actor: Actor::Agent,
                    text: args.text,
                    retriage: false,
                },
                now,
            )
        }
        ATTACH => {
            let args: AttachArgs = parse(arguments)?;
            store.attach_as(
                &AttachFeedbackRequest {
                    id: parse_id(&args.id)?,
                    source: args.path,
                    name: args.name,
                    media_type: args.media_type,
                    description: args.description,
                    sensitive: false,
                },
                Actor::Agent,
                now,
            )
        }
        other => return Err(format!("unknown feedback tool {other}")),
    })
}

fn parse<T: for<'de> Deserialize<'de>>(arguments: Value) -> Result<T, String> {
    serde_json::from_value(arguments).map_err(|error| format!("invalid arguments: {error}"))
}

fn parse_id(id: &str) -> Result<FeedbackId, String> {
    id.parse()
        .map_err(|error: bcode_feedback_models::FeedbackValidationError| error.to_string())
}

fn to_json(value: &impl serde::Serialize) -> Result<String, String> {
    serde_json::to_string(value).map_err(|_| "feedback result encoding failed".into())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    app: Option<String>,
    #[serde(default)]
    statuses: BTreeSet<FeedbackStatus>,
    triage_state: Option<TriageState>,
    category: Option<String>,
    #[serde(default)]
    tags: BTreeSet<String>,
    #[serde(default)]
    facets: Vec<FacetArg>,
    text: Option<String>,
    before: Option<String>,
    limit: Option<usize>,
    reporter: Option<bcode_feedback_models::ReporterKind>,
    order: Option<bcode_feedback_models::ListOrder>,
    offset: Option<usize>,
}

impl SearchArgs {
    fn into_query(self) -> Result<FeedbackQuery, String> {
        Ok(FeedbackQuery {
            app: self.app,
            statuses: self.statuses,
            triage_state: self.triage_state,
            category: self.category,
            tags: self.tags,
            facets: self
                .facets
                .into_iter()
                .map(|facet| (facet.key, facet.value))
                .collect(),
            text: self.text,
            before: self.before.as_deref().map(parse_id).transpose()?,
            limit: self.limit.unwrap_or(25),
            reporter: self.reporter,
            order: self.order.unwrap_or_default(),
            offset: self.offset,
        })
    }
}

/// One facet as a key/value record.
///
/// Facets travel as an array of records rather than a JSON object map because strict
/// provider tool dialects close every object and cannot express string-keyed maps.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FacetArg {
    key: String,
    value: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdArgs {
    id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordArgs {
    app: String,
    text: String,
    #[serde(default)]
    facets: Vec<FacetArg>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TriageArgs {
    id: String,
    title: String,
    summary: Option<String>,
    category: Option<String>,
    severity: Option<Severity>,
    #[serde(default)]
    tags: BTreeSet<String>,
    #[serde(default)]
    open_questions: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusArgs {
    id: String,
    status: FeedbackStatus,
    note: Option<String>,
    session_id: Option<String>,
    #[serde(default)]
    commits: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoteArgs {
    id: String,
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AttachArgs {
    id: String,
    path: String,
    name: String,
    media_type: String,
    description: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LinkArgs {
    from: String,
    to: String,
    kind: LinkKind,
}

pub fn definitions() -> Vec<ToolDefinition> {
    let id = json!({"type": "string", "description": "Feedback id, such as fb-12"});
    let statuses = json!(["open", "agent_resolved", "verified", "dismissed", "merged"]);
    let label = json!({"type": "string", "pattern": "^[a-z0-9._-]{1,64}$"});
    let facets = |description: &str| {
        json!({
            "type": "array",
            "description": description,
            "items": {
                "type": "object",
                "properties": {
                    "key": {"type": "string", "pattern": "^[a-z0-9._-]{1,64}$"},
                    "value": {"type": "string"}
                },
                "required": ["key", "value"],
                "additionalProperties": false
            }
        })
    };
    vec![
        tool(
            SEARCH,
            "Search recorded feedback across every application, newest first. Filters combine; \
             use it to find earlier feedback, duplicates, or related items before triaging. \
             Lists a compact summary per match (id, status, title or text excerpt, severity, \
             category, tags); read one in full with feedback.get. A page may hold fewer than \
             limit items to stay small: while next_before (or next_offset) is present, pass it \
             as before (or offset) to list the following matches.",
            &json!({
                "app": {"type": "string", "description": "Exact application id, such as bdata or bmux"},
                "statuses": {"type": "array", "items": {"enum": statuses}},
                "triage_state": {"enum": ["pending", "triaged"]},
                "category": label,
                "tags": {"type": "array", "items": label, "description": "Items must have every tag"},
                "facets": facets("Exact facet key/value pairs; items must match every one. Sensitive values never match"),
                "text": {"type": "string", "description": "Case-insensitive substring of the text, title or summary"},
                "before": {"type": "string", "description": "next_before from a previous page"},
                "limit": {"type": "integer", "minimum": 1, "maximum": MAX_PAGE_LIMIT},
                "reporter": {"enum": ["person", "agent", "detector"], "description": "Who filed the items"},
                "order": {"enum": ["newest", "occurrences", "last_seen"]},
                "offset": {"type": "integer", "minimum": 0, "description": "next_offset from a previous page, for orders other than newest"}
            }),
            &[],
        ),
        tool(
            GET,
            "Read one feedback item with its history: edits of its text (each keeping the \
             previous wording), notes, answers to triage questions, fields the person set, \
             attachments and status changes. Also reads one report by its id, such as r-17.",
            &json!({"id": {"type": "string", "description": "Feedback id, such as fb-12, or report id, such as r-17"}}),
            &["id"],
        ),
        tool(
            RECORD,
            "Record new feedback the person gave in this conversation about an application. \
             Use the person's words for text.",
            &json!({
                "app": {"type": "string", "pattern": "^[a-z0-9._-]{1,64}$", "description": "Application id, such as bcode, bdata or bmux"},
                "text": {"type": "string"},
                "facets": facets("Context such as [{\"key\": \"bcode.model\", \"value\": \"...\"}]")
            }),
            &["app", "text"],
        ),
        tool(
            TRIAGE,
            "Set or replace a feedback item's triage: a one-line title, a summary of the problem \
             and expectation, category, severity, tags, and questions only the person can answer. \
             Fields listed in the item's `overrides` were set by the person and keep their \
             values; do not ask again what `answers` already answer.",
            &json!({
                "id": id,
                "title": {"type": "string", "maxLength": 200},
                "summary": {"type": "string"},
                "category": label,
                "severity": {"enum": ["low", "medium", "high", "critical"]},
                "tags": {"type": "array", "items": label, "maxItems": 16},
                "open_questions": {"type": "array", "items": {"type": "string"}, "maxItems": 8}
            }),
            &["id", "title"],
        ),
        tool(
            SET_STATUS,
            "Mark feedback agent_resolved once a change addresses it, with a note, the session \
             and commits, or reopen it. Only the person can verify or dismiss feedback.",
            &json!({
                "id": id,
                "status": {"enum": ["open", "agent_resolved"]},
                "note": {"type": "string"},
                "session_id": {"type": "string"},
                "commits": {"type": "array", "items": {"type": "string"}, "maxItems": 16}
            }),
            &["id", "status"],
        ),
    ]
    .into_iter()
    .chain(curation_definitions(&id))
    .collect()
}

/// Definitions of the tools that link items and add notes and attachments.
fn curation_definitions(id: &Value) -> [ToolDefinition; 3] {
    [
        tool(
            LINK,
            "Link one feedback item to another: duplicate (same problem), related (shared area \
             or likely fix), or caused_by.",
            &json!({
                "from": id,
                "to": id,
                "kind": {"enum": ["duplicate", "related", "caused_by"]}
            }),
            &["from", "to", "kind"],
        ),
        tool(
            NOTE,
            "Add a note to a feedback item's history, such as what you found while \
             investigating it. Notes do not change its triage or status.",
            &json!({
                "id": id,
                "text": {"type": "string", "maxLength": 4096}
            }),
            &["id", "text"],
        ),
        tool(
            ATTACH,
            "Copy a file or directory into a feedback item, such as a log or screenshot that \
             shows the problem. The copy is kept with the item; symbolic links are refused.",
            &json!({
                "id": id,
                "path": {"type": "string", "description": "Absolute path of the file or directory"},
                "name": {"type": "string", "pattern": "^[A-Za-z0-9_-][A-Za-z0-9._-]{0,127}$", "description": "Plain name for the copy, such as server.log"},
                "media_type": {"type": "string", "description": "Such as text/plain or image/png"},
                "description": {"type": "string", "description": "What it shows and why it is attached"}
            }),
            &["id", "path", "name", "media_type"],
        ),
    ]
}

pub fn tool(
    name: &str,
    description: &str,
    properties: &Value,
    required: &[&str],
) -> ToolDefinition {
    ToolDefinition {
        name: name.into(),
        description: description.into(),
        input_schema: json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false
        }),
    }
}
