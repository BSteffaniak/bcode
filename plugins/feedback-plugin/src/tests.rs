use bcode_feedback_models::contract::client;
use bcode_feedback_models::wire::Wire as _;
use bcode_feedback_models::{
    Actor, AppRepository, AppRepositoryRequest, Facet, FeedbackItem, FeedbackPage, FeedbackStatus,
    NoteFeedbackRequest, RecordFeedbackRequest, ResolveFeedbackRequest, SetFeedbackStatusRequest,
};
use bcode_plugin_sdk::prelude::*;
use bcode_tool::{ToolInvocationRequest, ToolInvocationResponse};
use serde_json::{Value, json};

use crate::Feedback;
use crate::service::Serve;

/// The product context of a call under the plugin configuration `config`.
fn context(config: Value) -> ProductInvocationContext {
    ProductInvocationContext {
        config: bcode_plugin_sdk::PluginConfigContext {
            config,
            ..Default::default()
        },
        ..Default::default()
    }
}

/// `E`'s answer to the request `payload` is the JSON of, as it crosses the contract, or the
/// code it is refused with.
fn service_with_config<E: Serve>(
    feedback: &Feedback,
    payload: &impl serde::Serialize,
    config: Value,
) -> Result<E::Answer, String>
where
    E::Asked: serde::de::DeserializeOwned,
{
    let asked: E::Asked = serde_json::from_value(serde_json::to_value(payload).unwrap()).unwrap();
    let asked = E::asked(E::request(asked)).unwrap();
    E::serve(feedback, &context(config), asked)
        .map(|answer| E::Answer::from_wire(answer.to_wire()).unwrap())
        .map_err(|error| error.service_code().unwrap().to_owned())
}

fn service<E: Serve>(
    feedback: &Feedback,
    payload: &impl serde::Serialize,
) -> Result<E::Answer, String>
where
    E::Asked: serde::de::DeserializeOwned,
{
    service_with_config::<E>(feedback, payload, Value::Null)
}

fn tool(feedback: &Feedback, name: &str, arguments: Value) -> ToolInvocationResponse {
    tool_with_config(feedback, name, arguments, Value::Null)
}

fn tool_with_config(
    feedback: &Feedback,
    name: &str,
    arguments: Value,
    config: Value,
) -> ToolInvocationResponse {
    crate::tools::invoke(
        feedback,
        &context(config),
        &ToolInvocationRequest {
            tool_call_id: "call".into(),
            name: name.into(),
            arguments,
            preparation_descriptor: Value::Null,
        },
    )
}

fn at(state_dir: &std::path::Path) -> Feedback {
    Feedback {
        state_dir: Some(state_dir.to_owned()),
        ..Feedback::default()
    }
}

fn plugin() -> (tempfile::TempDir, Feedback) {
    let dir = tempfile::tempdir().unwrap();
    let feedback = at(dir.path());
    (dir, feedback)
}

fn record_sensitive(plugin: &Feedback) -> FeedbackItem {
    service::<client::RecordFeedbackEndpoint>(
        plugin,
        &RecordFeedbackRequest {
            app: "bdata".into(),
            text: "Copy failed with an error".into(),
            facets: vec![
                Facet::new("bdata.dialect", "postgres"),
                Facet {
                    key: "bdata.connection".into(),
                    value: "postgres://user:hunter2@db".into(),
                    sensitive: true,
                },
            ],
        },
    )
    .unwrap()
}

#[test]
fn clients_see_sensitive_values_but_tools_never_do() {
    let (_dir, plugin) = plugin();
    let item = record_sensitive(&plugin);

    let read: FeedbackItem =
        service::<client::GetEndpoint>(&plugin, &json!({"id": item.id})).unwrap();
    assert!(
        read.facets
            .iter()
            .any(|facet| facet.value.contains("hunter2"))
    );

    for (name, arguments) in [
        ("feedback.get", json!({"id": item.id.to_string()})),
        ("feedback.search", json!({"app": "bdata"})),
        ("feedback.search", json!({"text": "copy failed"})),
    ] {
        let result = tool(&plugin, name, arguments);
        assert!(!result.is_error, "{name}: {}", result.output);
        assert!(
            !result.output.contains("hunter2"),
            "{name} leaked a sensitive value"
        );
        let value: Value = serde_json::from_str(&result.output).unwrap();
        let found = if name == "feedback.get" {
            value["id"] == json!(item.id)
        } else {
            value["items"][0]["id"] == json!(item.id.to_string())
        };
        assert!(found, "{name} missed the item");
    }
    // Search lists compact summaries; reading the item shows its public facets.
    let read = tool(&plugin, "feedback.get", json!({"id": item.id.to_string()}));
    assert!(
        read.output.contains("postgres"),
        "feedback.get dropped a public facet"
    );
}

#[test]
fn agent_tools_triage_and_resolve_but_cannot_verify() {
    let (_dir, plugin) = plugin();
    let item = record_sensitive(&plugin);
    let id = item.id.to_string();

    let triaged = tool(
        &plugin,
        "feedback.triage",
        json!({"id": id, "title": "Copy fails for postgres results", "category": "bug",
               "severity": "high", "tags": ["clipboard"]}),
    );
    assert!(!triaged.is_error, "{}", triaged.output);

    let resolved = tool(
        &plugin,
        "feedback.set_status",
        json!({"id": id, "status": "agent_resolved", "note": "Handled the error", "commits": ["abc123"]}),
    );
    assert!(!resolved.is_error, "{}", resolved.output);

    let verify = tool(
        &plugin,
        "feedback.set_status",
        json!({"id": id, "status": "verified"}),
    );
    assert!(verify.is_error, "agents must not verify");

    let page: FeedbackPage =
        service::<client::ListFeedbackEndpoint>(&plugin, &json!({"limit": 10})).unwrap();
    let stored = &page.items[0];
    assert_eq!(stored.status, FeedbackStatus::AgentResolved);
    assert_eq!(stored.status_change.as_ref().unwrap().by, Actor::Agent);
    assert_eq!(
        stored.triage.as_ref().unwrap().title,
        "Copy fails for postgres results"
    );
}

#[test]
fn service_status_changes_act_for_the_person_whatever_the_payload_says() {
    let (_dir, plugin) = plugin();
    let item = record_sensitive(&plugin);
    let verified: FeedbackItem = service::<client::SetStatusEndpoint>(
        &plugin,
        &SetFeedbackStatusRequest {
            id: item.id,
            status: FeedbackStatus::Verified,
            actor: Actor::Agent,
            note: None,
            session_id: None,
            commits: Vec::new(),
        },
    )
    .unwrap();
    assert_eq!(verified.status, FeedbackStatus::Verified);
    assert_eq!(verified.status_change.unwrap().by, Actor::User);
}

#[test]
fn outside_agents_note_and_resolve_as_agents_but_never_verify() {
    let (_dir, plugin) = plugin();
    let item = record_sensitive(&plugin);
    let noted: FeedbackItem = service::<client::AgentNoteEndpoint>(
        &plugin,
        &NoteFeedbackRequest {
            id: item.id,
            actor: Actor::User,
            text: "found the cause".into(),
            retriage: false,
        },
    )
    .unwrap();
    assert_eq!(noted.history.last().unwrap().by, Actor::Agent);
    let person: FeedbackItem = service::<client::NoteEndpoint>(
        &plugin,
        &NoteFeedbackRequest {
            id: item.id,
            actor: Actor::Agent,
            text: "thanks".into(),
            retriage: false,
        },
    )
    .unwrap();
    assert_eq!(
        person.history.last().unwrap().by,
        Actor::User,
        "the person's note operation stays the person's"
    );

    let resolve = ResolveFeedbackRequest {
        id: item.id,
        note: "fixed".into(),
        session_id: Some("run-1".into()),
        commits: vec!["abc1234".into()],
    };
    let resolved: FeedbackItem = service::<client::ResolveEndpoint>(&plugin, &resolve).unwrap();
    assert_eq!(resolved.status, FeedbackStatus::AgentResolved);
    let change = resolved.status_change.unwrap();
    assert_eq!(
        (change.by, change.session_id.as_deref()),
        (Actor::Agent, Some("run-1"))
    );

    // Once the person verified it, an agent cannot change it.
    let _: FeedbackItem = service::<client::SetStatusEndpoint>(
        &plugin,
        &SetFeedbackStatusRequest {
            id: item.id,
            status: FeedbackStatus::Verified,
            actor: Actor::User,
            note: None,
            session_id: None,
            commits: Vec::new(),
        },
    )
    .unwrap();
    assert_eq!(
        service::<client::ResolveEndpoint>(&plugin, &resolve).unwrap_err(),
        "forbidden"
    );

    let other = record_sensitive(&plugin);
    let refused = service_with_config::<client::ResolveEndpoint>(
        &plugin,
        &ResolveFeedbackRequest {
            id: other.id,
            ..resolve
        },
        json!({"agent_resolution": "disabled"}),
    );
    assert_eq!(refused.unwrap_err(), "forbidden");
}

#[test]
fn configuration_can_withhold_agent_resolution() {
    let (_dir, plugin) = plugin();
    let item = record_sensitive(&plugin);
    let result = tool_with_config(
        &plugin,
        "feedback.set_status",
        json!({"id": item.id.to_string(), "status": "agent_resolved"}),
        json!({"agent_resolution": "disabled"}),
    );
    assert!(result.is_error);
}

#[test]
fn configuration_maps_applications_to_repositories() {
    let (_dir, plugin) = plugin();
    let config = json!({"repos": {"bmux": " ~/src/bmux ", "blank": ""}});
    let repository = |app: &str| -> AppRepository {
        service_with_config::<client::AppRepositoryEndpoint>(
            &plugin,
            &AppRepositoryRequest { app: app.into() },
            config.clone(),
        )
        .unwrap()
    };
    assert_eq!(repository("bmux").path.as_deref(), Some("~/src/bmux"));
    assert_eq!(
        repository("blank").path,
        None,
        "an empty entry is no mapping"
    );
    assert_eq!(repository("bcode").path, None);
}

#[test]
fn configuration_chooses_what_to_do_with_an_unwritable_intake_session() {
    use bcode_feedback_models::IncompatibleIntake;
    let (_dir, plugin) = plugin();
    let policy = |config: serde_json::Value| -> IncompatibleIntake {
        service_with_config::<client::IntakePolicyEndpoint>(&plugin, &(), config)
            .unwrap()
            .incompatible_intake
    };
    assert_eq!(policy(json!({})), IncompatibleIntake::NewSession);
    assert_eq!(
        policy(json!({"incompatible_intake": "block"})),
        IncompatibleIntake::Block
    );
    assert_eq!(
        policy(json!({"incompatible_intake": "new_session"})),
        IncompatibleIntake::NewSession
    );
    assert_eq!(
        policy(json!({"incompatible_intake": "sometimes"})),
        IncompatibleIntake::NewSession,
        "an unrecognized value keeps the default"
    );
}

#[test]
fn invalid_tool_arguments_are_reported_to_the_model() {
    let (_dir, plugin) = plugin();
    let result = tool(
        &plugin,
        "feedback.get",
        json!({"id": "fb-1", "extra": true}),
    );
    assert!(result.is_error);
    let result = tool(
        &plugin,
        "feedback.record",
        json!({"app": "Not Valid", "text": "x"}),
    );
    assert!(result.is_error);
}

#[test]
fn every_tool_schema_is_closed_and_strict_portable() {
    let strict = bcode_model_schema::SchemaDialect {
        object_properties: bcode_model_schema::ObjectPropertyPolicy::RequireAllAndClose,
        ..bcode_model_schema::SchemaDialect::default()
    };
    for definition in crate::tools::definitions() {
        assert_eq!(
            definition.input_schema["additionalProperties"], false,
            "{}",
            definition.name
        );
        if let Err(error) = bcode_model_schema::normalize(&definition.input_schema, &strict) {
            panic!("{} is not strict-portable: {error}", definition.name);
        }
    }
}

#[test]
fn tools_record_and_search_facets_as_key_value_records() {
    let (_dir, plugin) = plugin();
    let recorded = tool(
        &plugin,
        "feedback.record",
        json!({
            "app": "bcode",
            "text": "slow",
            "facets": [{"key": "bcode.model", "value": "gpt-6-luna"}]
        }),
    );
    assert!(!recorded.is_error, "{}", recorded.output);
    let found = tool(
        &plugin,
        "feedback.search",
        json!({"facets": [{"key": "bcode.model", "value": "gpt-6-luna"}]}),
    );
    assert!(!found.is_error, "{}", found.output);
    let found: Value = serde_json::from_str(&found.output).unwrap();
    assert_eq!(found["items"].as_array().unwrap().len(), 1);
    let missing = tool(
        &plugin,
        "feedback.search",
        json!({"facets": [{"key": "bcode.model", "value": "other"}]}),
    );
    let missing: Value = serde_json::from_str(&missing.output).unwrap();
    assert_eq!(
        missing["items"].as_array().unwrap().as_slice(),
        [] as [Value; 0]
    );
}

#[test]
fn recording_for_triage_saves_the_request_and_dispatch_operations_are_served() {
    use bcode_feedback_models::{
        LeaseDueTriageRequest, RecordForTriageRequest, RequestTriageRequest, TriageDispatchState,
        TriageFailedRequest, TriageIntent, TriageLease,
    };
    let dir = tempfile::tempdir().unwrap();
    let plugin = at(dir.path());
    let item: FeedbackItem = service::<client::RecordForTriageEndpoint>(
        &plugin,
        &RecordForTriageRequest {
            item: RecordFeedbackRequest {
                app: "bmux".into(),
                text: "the pane froze".into(),
                facets: Vec::new(),
            },
            triage: TriageIntent::Requested { instructions: None },
        },
    )
    .unwrap();
    let state = |item: &FeedbackItem| item.triage_dispatch.as_ref().map(|dispatch| dispatch.state);
    assert_eq!(state(&item), Some(TriageDispatchState::Queued));

    let leases: Vec<TriageLease> = service::<client::LeaseDueTriageEndpoint>(
        &plugin,
        &LeaseDueTriageRequest {
            holder: "test".into(),
            lease_ms: 60_000,
            limit: 4,
            ignore_retry_delay: false,
        },
    )
    .unwrap();
    assert_eq!(leases.len(), 1);
    let blocked: FeedbackItem = service::<client::TriageFailedEndpoint>(
        &plugin,
        &TriageFailedRequest {
            id: item.id,
            holder: "test".into(),
            generation: leases[0].generation,
            reason: "the intake session refused the turn".into(),
            retry: false,
        },
    )
    .unwrap();
    assert_eq!(state(&blocked), Some(TriageDispatchState::Blocked));
    let again: FeedbackItem =
        service::<client::RequestTriageEndpoint>(&plugin, &RequestTriageRequest { id: item.id })
            .unwrap();
    assert_eq!(state(&again), Some(TriageDispatchState::Queued));

    let invalid = service::<client::RecordForTriageEndpoint>(
        &plugin,
        &RecordForTriageRequest {
            item: RecordFeedbackRequest {
                app: "bmux".into(),
                text: "x".into(),
                facets: Vec::new(),
            },
            triage: TriageIntent::Requested {
                instructions: Some(" ".into()),
            },
        },
    );
    assert_eq!(invalid.unwrap_err(), "invalid_request");
}

#[test]
fn people_edit_answer_and_detach_through_the_service_and_agents_note_and_attach_through_tools() {
    use bcode_feedback_models::{
        DetachFeedbackRequest, EditFeedbackRequest, FeedbackChange, NoteFeedbackRequest,
        UpdateFeedbackRequest,
    };
    let (dir, plugin) = plugin();
    let item = record_sensitive(&plugin);
    let edited: FeedbackItem = service::<client::EditEndpoint>(
        &plugin,
        &EditFeedbackRequest {
            id: item.id,
            text: "clearer wording".into(),
            retriage: None,
        },
    )
    .unwrap();
    assert_eq!(edited.text, "clearer wording");
    // Service callers act for the person, whatever the payload says.
    let noted: FeedbackItem = service::<client::NoteEndpoint>(
        &plugin,
        &NoteFeedbackRequest {
            id: item.id,
            actor: Actor::Agent,
            text: "from the person".into(),
            retriage: false,
        },
    )
    .unwrap();
    assert_eq!(noted.history.last().unwrap().by, Actor::User);
    let mut update = UpdateFeedbackRequest::new(item.id);
    update.set.title = Some("Person's title".into());
    let updated: FeedbackItem = service::<client::UpdateEndpoint>(&plugin, &update).unwrap();
    assert_eq!(updated.headline(), "Person's title");

    let log = dir.path().join("server.log");
    std::fs::write(&log, "panic at line 3").unwrap();
    let attached = tool(
        &plugin,
        "feedback.attach",
        json!({
            "id": item.id.to_string(),
            "path": log.to_string_lossy(),
            "name": "server.log",
            "media_type": "text/plain",
            "description": "the panic"
        }),
    );
    assert!(!attached.is_error, "{}", attached.output);
    let noted = tool(
        &plugin,
        "feedback.note",
        json!({ "id": item.id.to_string(), "text": "the panic comes from the parser" }),
    );
    assert!(!noted.is_error, "{}", noted.output);
    let read = tool(
        &plugin,
        "feedback.get",
        json!({ "id": item.id.to_string() }),
    );
    let seen: FeedbackItem = serde_json::from_str(&read.output).unwrap();
    let agent_changes: Vec<&str> = seen
        .history
        .iter()
        .filter(|event| event.by == Actor::Agent)
        .map(|event| event.change.kind())
        .collect();
    assert_eq!(agent_changes, vec!["attached", "note"]);
    assert_eq!(seen.overrides.title.as_deref(), Some("Person's title"));
    assert!(seen.history.iter().any(|event| matches!(
        &event.change,
        FeedbackChange::Edited { previous, .. } if previous == &item.text
    )));

    let detached: FeedbackItem = service::<client::DetachEndpoint>(
        &plugin,
        &DetachFeedbackRequest {
            id: item.id,
            ordinal: 1,
            actor: Actor::Agent,
        },
    )
    .unwrap();
    assert_eq!(detached.attachments.len(), 0);
}

fn prepare_report(host_context: Vec<bcode_tool::ToolHostContextEntry>) -> Value {
    crate::tools::prepare(
        &context(Value::Null),
        &bcode_tool::ToolPreparationRequest {
            invocation: bcode_tool::ToolInvocationDescriptor {
                invocation_id: "call".into(),
                tool_name: "feedback.report".into(),
                arguments: json!({"title": "page_create was not offered", "what_happened": "missing"}),
            },
            host_context,
        },
    )
    .unwrap()
    .descriptor
}

fn report_with(
    feedback: &Feedback,
    descriptor: Value,
    arguments: Value,
    config: Value,
) -> ToolInvocationResponse {
    crate::tools::invoke(
        feedback,
        &context(config),
        &ToolInvocationRequest {
            tool_call_id: "call".into(),
            name: "feedback.report".into(),
            arguments,
            preparation_descriptor: descriptor,
        },
    )
}

#[test]
fn agent_reports_carry_the_calling_session_model_and_profile_and_return_at_once() {
    let (_dir, plugin) = plugin();
    let descriptor = prepare_report(vec![
        bcode_tool::ToolHostContextEntry {
            schema: bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA.into(),
            schema_version: 1,
            payload: json!({"working_directory": "/tmp", "workspace_id": "s-workspace"}),
        },
        bcode_tool::ToolHostContextEntry {
            schema: "bcode.session-runtime".into(),
            schema_version: 1,
            payload: json!({"session_id": "s-1", "agent_id": "build", "provider_plugin_id": "bcode.fake-provider", "model_id": "fake-echo"}),
        },
    ]);
    let arguments = json!({
        "title": "page_create was not offered",
        "what_happened": "The instructions mention page_create but it was not in my tool list.",
        "fingerprint": "missing tool: page_create"
    });
    let first = report_with(&plugin, descriptor.clone(), arguments.clone(), Value::Null);
    assert!(!first.is_error, "{}", first.output);
    let first: Value = serde_json::from_str(&first.output).unwrap();
    assert_eq!(first["state"], "filed");
    assert!(
        first["message"]
            .as_str()
            .unwrap()
            .starts_with("received as r-1")
    );
    let item: FeedbackItem =
        service::<client::GetEndpoint>(&plugin, &json!({"id": first["item"]})).unwrap();
    let reporter = item.reporter.unwrap();
    assert_eq!(reporter.session_id.as_deref(), Some("s-1"));
    assert_eq!(
        reporter.model.as_deref(),
        Some("bcode.fake-provider/fake-echo")
    );
    assert_eq!(reporter.profile.as_deref(), Some("build"));
    assert_eq!(
        item.fingerprint.unwrap().to_string(),
        "tool_unavailable:page_create"
    );
    // The same problem from the same session raises the repeat count.
    let again = report_with(&plugin, descriptor, arguments, Value::Null);
    let again: Value = serde_json::from_str(&again.output).unwrap();
    assert_eq!(again["state"], "attached");
    assert_eq!(again["item"], first["item"]);
}

#[test]
fn configuration_turns_agent_reports_and_detectors_off_and_sets_caps() {
    let (_dir, plugin) = plugin();
    let off = json!({"agent_reports": "off"});
    let listed = crate::tools::list(&context(off.clone()));
    let listed = |name: &str| listed.tools.iter().any(|tool| tool.name == name);
    assert!(!listed("feedback.report"));
    assert!(listed("feedback.adjudicate"));
    let refused = report_with(
        &plugin,
        Value::Null,
        json!({"title": "t", "what_happened": "w"}),
        off,
    );
    assert!(refused.is_error);
    assert!(refused.output.contains("agent_reports"));

    let detector = bcode_feedback_models::ReportFeedbackRequest {
        report: bcode_feedback_models::AgentReport {
            app: "bcode".into(),
            title: "plugin failed".into(),
            what_happened: "bcode.page did not load".into(),
            expected: None,
            impact: None,
            evidence: None,
            area: None,
            fingerprint: Some("plugin_load_failed:bcode.page".into()),
        },
        reporter: bcode_feedback_models::Reporter::new(
            bcode_feedback_models::ReporterKind::Detector,
        ),
        delivery_id: None,
        transcript: None,
        reported_at_ms: None,
        imported: false,
        target_origin: None,
        destination_unknown: false,
        session_authority: None,
    };
    let report =
        |config: Value| service_with_config::<client::ReportEndpoint>(&plugin, &detector, config);
    assert_eq!(
        report(json!({"detectors": "off"})).unwrap_err(),
        "forbidden"
    );

    let receipt = report(json!({"max_new_per_session": 0})).unwrap();
    // A detector report without a session is only held by the daily cap.
    assert_eq!(receipt.state, bcode_feedback_models::ReportState::Filed);
}

#[test]
fn invalid_policy_values_are_reported_and_replaced_by_defaults() {
    let defaults = bcode_feedback_models::ReportPolicy::default();
    let read = |config: Value| crate::policy::report_policy(&context(config));

    let one_wrong = read(json!({"max_new_per_day": "many", "max_new_per_session": 7}));
    assert_eq!(one_wrong.policy.max_new_per_session, 7, "the rest applies");
    assert_eq!(one_wrong.policy.max_new_per_day, defaults.max_new_per_day);
    assert_eq!(one_wrong.problems.len(), 1);
    for part in ["max_new_per_day", "many", "20"] {
        assert!(
            one_wrong.problems[0].contains(part),
            "{:?}",
            one_wrong.problems
        );
    }

    let misordered = read(json!({"attach_threshold": 0.2, "review_threshold": 0.5}));
    assert_eq!(misordered.policy, defaults);
    assert_eq!(misordered.problems.len(), 1);

    let all_wrong = read(json!({
        "max_new_per_session": -1,
        "max_new_per_day": 1.5,
        "attach_threshold": 1001,
        "review_threshold": 1.1,
        "audit_sample": [],
    }));
    assert_eq!(all_wrong.policy, defaults);
    assert_eq!(all_wrong.problems.len(), 5);

    assert_eq!(
        read(json!({"attach_threshold": 0.9})).problems,
        Vec::<String>::new()
    );
}

#[test]
fn an_invalid_policy_value_stops_nothing_and_shows_in_the_statistics() {
    let (_dir, plugin) = plugin();
    let item = record_sensitive(&plugin);
    let config = json!({"attach_threshold": 0.2, "review_threshold": 0.5});
    let read: FeedbackItem = service_with_config::<client::GetEndpoint>(
        &plugin,
        &json!({"id": item.id}),
        config.clone(),
    )
    .unwrap();
    assert_eq!(read.id, item.id);
    let stats = service_with_config::<client::StatsEndpoint>(&plugin, &(), config.clone()).unwrap();
    assert_eq!(stats.policy_problems.len(), 1);
    assert!(stats.policy_problems[0].contains("attach_threshold"));
    let filed = report_with(
        &plugin,
        Value::Null,
        json!({"title": "t", "what_happened": "w"}),
        config,
    );
    assert!(!filed.is_error, "{}", filed.output);
    let corrected = service::<client::StatsEndpoint>(&plugin, &()).unwrap();
    assert_eq!(corrected.policy_problems, Vec::<String>::new());
}

#[test]
fn a_report_is_read_in_full_by_its_id() {
    let (_dir, plugin) = plugin();
    let long = "why ".repeat(600);
    report_with(
        &plugin,
        Value::Null,
        json!({"title": "t", "what_happened": long}),
        Value::Null,
    );
    let read = tool(&plugin, "feedback.get", json!({"id": "r-1"}));
    assert!(!read.is_error, "{}", read.output);
    let read: Value = serde_json::from_str(&read.output).unwrap();
    assert_eq!(read["report"]["what_happened"], long);
    assert!(tool(&plugin, "feedback.get", json!({"id": "r-9"})).is_error);
}

#[test]
fn guidance_follows_the_offered_tools_and_the_agent_reports_switch() {
    let request = bcode_plugin_sdk::prompt_contribution::PromptContributionRequest {
        session_id: "s".into(),
        agent_id: Some("build".into()),
        offered_tools: vec!["feedback.report".into()],
        working_directory: None,
        ..Default::default()
    };
    let ask = |config: Value| crate::guidance_sections(&context(config), &request);
    assert_eq!(ask(Value::Null).len(), 1);
    assert_eq!(ask(json!({"agent_reports": "off"})), Vec::new());
}

/// Page through every match of `arguments`, returning the listed ids in order.
fn search_all(plugin: &Feedback, arguments: &Value, cursor: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut arguments = arguments.clone();
    for _ in 0..100 {
        let page = tool(plugin, "feedback.search", arguments.clone());
        assert!(!page.is_error, "{}", page.output);
        assert!(page.output.chars().count() <= crate::search::MAX_OUTPUT_CHARS);
        let page: Value = serde_json::from_str(&page.output).unwrap();
        let items = page["items"].as_array().unwrap();
        ids.extend(
            items
                .iter()
                .map(|item| item["id"].as_str().unwrap().to_owned()),
        );
        let next = &page[format!("next_{cursor}")];
        if next.is_null() {
            return ids;
        }
        assert!(!items.is_empty(), "a page made no progress");
        arguments[cursor] = next.clone();
    }
    panic!("paging did not finish");
}

#[test]
fn bounded_search_pages_reach_every_match_exactly_once() {
    let (_dir, plugin) = plugin();
    let mut expected = Vec::new();
    for n in 0..60 {
        let recorded = tool(
            &plugin,
            "feedback.record",
            json!({"app": "bcode", "text": format!("match {n} {}", "long detail ".repeat(300))}),
        );
        let recorded: FeedbackItem = serde_json::from_str(&recorded.output).unwrap();
        expected.push(recorded.id.to_string());
        tool(
            &plugin,
            "feedback.record",
            json!({"app": "bcode", "text": format!("other {n}")}),
        );
    }
    let newest = search_all(&plugin, &json!({"text": "match", "limit": 100}), "before");
    let mut newest_first = expected.clone();
    newest_first.reverse();
    assert_eq!(newest, newest_first);

    let mut ordered = search_all(
        &plugin,
        &json!({"text": "match", "limit": 100, "order": "last_seen"}),
        "offset",
    );
    assert_eq!(ordered.len(), expected.len());
    ordered.sort();
    ordered.dedup();
    let mut sorted = expected;
    sorted.sort();
    assert_eq!(ordered, sorted);
}

#[test]
fn feedback_reads_connect_without_resolving_provider_authentication() {
    use clap::Parser as _;
    let command = |args: &[&str]| {
        bcode_feedback_cli::FeedbackCli::try_parse_from(
            std::iter::once("feedback").chain(args.iter().copied()),
        )
        .unwrap()
        .command
    };
    let without = || bcode_client::BcodeClient::new(bcode_ipc::default_endpoint());
    for read in [&["list"][..], &["show", "fb-1"], &["note", "fb-1", "again"]] {
        let _client = crate::command_client(
            &command(read),
            || panic!("{read:?} resolved provider authentication"),
            without,
        );
    }
    for model_work in [&["triage", "fb-1"][..], &["submit", "--app", "a", "text"]] {
        let resolved = std::cell::Cell::new(false);
        let _client = crate::command_client(
            &command(model_work),
            || {
                resolved.set(true);
                without()
            },
            || panic!("{model_work:?} skipped provider authentication"),
        );
        assert!(resolved.get(), "{model_work:?}");
    }
}

#[test]
fn repository_url_normalization_strips_credentials_queries_fragments_and_dot_git() {
    assert_eq!(
        crate::reporting::normalize_repo_url(
            "https://token:secret@github.com/BSteffaniak/bcode.git"
        ),
        Some("BSteffaniak/bcode".into())
    );
    assert_eq!(
        crate::reporting::normalize_repo_url("git@github.com:BSteffaniak/bcode.git"),
        Some("BSteffaniak/bcode".into())
    );
    assert_eq!(
        crate::reporting::normalize_repo_url("https://github.com/BSteffaniak/bcode/"),
        Some("BSteffaniak/bcode".into())
    );
    // Synthetic signed URLs with query strings and fragments must never persist secrets.
    assert_eq!(
        crate::reporting::normalize_repo_url(
            "https://user:pass@github.com/BSteffaniak/bcode.git?token=secret_sig&expires=999#main"
        ),
        Some("BSteffaniak/bcode".into())
    );
    assert_eq!(
        crate::reporting::normalize_repo_url(
            "ssh://git@github.com/BSteffaniak/bcode?api_key=leak#ref"
        ),
        Some("BSteffaniak/bcode".into())
    );
    assert_eq!(
        crate::reporting::normalize_repo_url(
            "git@github.com:BSteffaniak/bcode.git?access_token=abc#branch"
        ),
        Some("BSteffaniak/bcode".into())
    );
}

#[test]
fn imported_reports_do_not_capture_local_transcript_or_overwrite_unknown_origin_fields() {
    let (_dir, plugin) = plugin();
    let foreign = bcode_feedback_models::ReportFeedbackRequest {
        report: bcode_feedback_models::AgentReport {
            app: "bcode".into(),
            title: "foreign crash".into(),
            what_happened: "crashed on remote machine".into(),
            expected: None,
            impact: None,
            evidence: None,
            area: None,
            fingerprint: Some("tool_error:remote:crash".into()),
        },
        reporter: bcode_feedback_models::Reporter {
            kind: bcode_feedback_models::ReporterKind::Agent,
            session_id: Some("00000000-0000-0000-0000-000000000001".into()),
            model: None,
            profile: None,
            // Intentionally absent on origin: must remain None, not filled with collector version.
            app_version: None,
            machine: Some("remote-vm".into()),
            collected_by: None,
            repository: None,
        },
        delivery_id: Some("import-1".into()),
        transcript: None,
        reported_at_ms: Some(12_345),
        imported: true,
        target_origin: None,
        destination_unknown: false,
        session_authority: None,
    };
    let cfg = json!({
        "machine": "collector-laptop",
        "include_transcript": true,
    });
    let receipt = service_with_config::<client::ReportEndpoint>(&plugin, &foreign, cfg).unwrap();
    assert_eq!(receipt.state, bcode_feedback_models::ReportState::Filed);

    let item: FeedbackItem =
        service::<client::GetEndpoint>(&plugin, &json!({"id": receipt.item.unwrap()})).unwrap();
    assert_eq!(item.occurrences.len(), 1);
    let occ = &item.occurrences[0];
    assert_eq!(occ.reporter.machine.as_deref(), Some("remote-vm"));
    assert_eq!(
        occ.reporter.app_version, None,
        "missing origin app_version must stay unknown on import"
    );
    assert!(
        !occ.has_transcript,
        "imported report must never capture a local transcript"
    );
}

#[test]
fn transcript_policy_defaults_off_and_clamps_size_limit() {
    let default = crate::policy::transcript_policy(&context(Value::Null));
    assert!(!default.include);
    assert_eq!(
        default.max_bytes,
        bcode_feedback_models::DEFAULT_MAX_TRANSCRIPT_BYTES
    );

    let enabled = crate::policy::transcript_policy(&context(json!({
        "include_transcript": true,
        "max_transcript_bytes": 99_999_999
    })));
    assert!(enabled.include);
    assert_eq!(
        enabled.max_bytes,
        bcode_feedback_models::MAX_TRANSCRIPT_BYTES_LIMIT
    );
}

#[test]
fn offline_remote_report_queues_in_local_outbox_and_exports() {
    let (_dir, plugin) = plugin();
    // Bind and drop a loopback port so connection is refused immediately.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);

    let cfg = json!({
        "machine": "vm-offline",
        "remote": {
            "url": format!("http://{addr}"),
            "token": "unused-token"
        }
    });
    let reply = tool_with_config(
        &plugin,
        "feedback.report",
        json!({
            "title": "offline bug",
            "what_happened": "failed while disconnected",
            "fingerprint": "tool_error:shell.run:timeout"
        }),
        cfg.clone(),
    );
    assert!(!reply.is_error, "{}", reply.output);
    assert!(reply.output.contains("queued locally (offline)"));

    let exported: bcode_feedback_models::ExportReportsPage =
        service_with_config::<client::ExportReportsEndpoint>(
            &plugin,
            &bcode_feedback_models::ExportReportsRequest {
                limit: 10,
                ..bcode_feedback_models::ExportReportsRequest::default()
            },
            cfg,
        )
        .unwrap();
    assert_eq!(exported.reports.len(), 1);
    assert!(!exported.has_more);
    assert_eq!(
        exported.reports[0].reporter.machine.as_deref(),
        Some("vm-offline")
    );
    assert_eq!(exported.reports[0].report.title, "offline bug");
    assert!(exported.reports[0].delivery_id.is_some());
}

#[test]
fn machine_configured_remote_plugin_reports_non_owner_access_on_flush() {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    let dir = tempfile::tempdir().unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();

    let owner_file = dir.path().join("owner.json");
    let vm_file = dir.path().join("vm-worker.json");
    let owner_pub =
        bcode_feedback::remote::write_device_file(&owner_file, "https://m.example", "owner")
            .unwrap();
    let vm_pub =
        bcode_feedback::remote::write_device_file(&vm_file, "https://m.example", "vm-worker")
            .unwrap();

    let owner_only_hits = Arc::new(AtomicUsize::new(0));
    let (origin, server) = rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");
        let store = Arc::new(Mutex::new(
            bcode_feedback::FeedbackStore::open_in_state_dir(&dir.path().join("remote-state"))
                .unwrap(),
        ));
        let auth = Arc::new(
            bcode_feedback::http_server::StandaloneAuth::open(
                origin.clone(),
                BTreeMap::from([("owner".to_owned(), owner_pub)]),
                None,
                None,
                Arc::new(|| {
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs())
                }),
            )
            .unwrap(),
        );
        auth.register_machine(
            "vm-worker",
            bcode_feedback::http_server::StandaloneMachine {
                public_key: vm_pub,
                expires_at: None,
            },
        )
        .unwrap();
        let hits = Arc::clone(&owner_only_hits);
        let app = bcode_feedback::http_server::standalone_router(
            store,
            bcode_feedback::http_server::FeedbackHttpOptions::default(),
            auth,
            bcode_feedback::http_server::system_clock_ms(),
        )
        .layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| {
                let hits = Arc::clone(&hits);
                async move {
                    let path = req.uri().path();
                    if path.starts_with("/v1/feedback/triage")
                        || path.starts_with("/v1/feedback/adjudication")
                        || path.starts_with("/v1/feedback/notices")
                        || path == "/v1/feedback/reports/settle"
                    {
                        hits.fetch_add(1, Ordering::Relaxed);
                    }
                    next.run(req).await
                }
            },
        ));
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (origin, handle)
    });

    let (_plugin_dir, plugin) = plugin();
    let cfg = json!({
        "remote": {
            "url": origin,
            "device": vm_file.to_string_lossy()
        }
    });
    let flushed: bcode_feedback_models::OutboxFlushResult =
        service_with_config::<client::FlushOutboxEndpoint>(&plugin, &(), cfg).unwrap();
    assert!(
        !flushed.owner_access,
        "machine-scoped remote must signal owner_access=false so dispatcher skips owner routes"
    );
    assert_eq!(owner_only_hits.load(Ordering::Relaxed), 0);

    server.abort();
}

fn start_test_standalone_server(
    rt: &tokio::runtime::Runtime,
    store: std::sync::Arc<std::sync::Mutex<bcode_feedback::FeedbackStore>>,
    owner_pub: String,
    hit_counter: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
) -> (String, tokio::task::JoinHandle<()>) {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let auth = Arc::new(
            bcode_feedback::http_server::StandaloneAuth::open(
                origin.clone(),
                BTreeMap::from([("owner".to_owned(), owner_pub)]),
                None,
                None,
                Arc::new(|| {
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs())
                }),
            )
            .unwrap(),
        );
        let mut app = bcode_feedback::http_server::standalone_router(
            store,
            bcode_feedback::http_server::FeedbackHttpOptions::default(),
            auth,
            bcode_feedback::http_server::system_clock_ms(),
        );
        if let Some(hits) = hit_counter {
            app = app.layer(axum::middleware::from_fn(
                move |req: axum::extract::Request, next: axum::middleware::Next| {
                    let hits = Arc::clone(&hits);
                    async move {
                        hits.fetch_add(1, Ordering::Relaxed);
                        next.run(req).await
                    }
                },
            ));
        }
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (origin, handle)
    })
}

fn imported_for_origin_request(origin: &str) -> bcode_feedback_models::ReportFeedbackRequest {
    bcode_feedback_models::ReportFeedbackRequest {
        report: bcode_feedback_models::AgentReport {
            app: "bcode".into(),
            title: "service A secret failure".into(),
            what_happened: "failed while A was offline".into(),
            expected: None,
            impact: None,
            evidence: None,
            area: None,
            fingerprint: Some("tool_error:service_a:secret".into()),
        },
        reporter: bcode_feedback_models::Reporter {
            session_id: Some("s-from-a".into()),
            machine: Some("remote-vm-a".into()),
            ..bcode_feedback_models::Reporter::new(bcode_feedback_models::ReporterKind::Agent)
        },
        delivery_id: Some("a-bound-1".into()),
        transcript: Some(bcode_feedback_models::OccurrenceTranscript::new(
            "CONFIDENTIAL_TRANSCRIPT_FOR_A".into(),
            false,
            Some(2),
        )),
        reported_at_ms: Some(10_000),
        imported: true,
        target_origin: Some(origin.to_owned()),
        destination_unknown: false,
        session_authority: None,
    }
}

#[test]
fn imported_report_bound_to_other_origin_is_preserved_locally_and_never_forwarded() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    let dir = tempfile::tempdir().unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();

    let alpha_file = dir.path().join("owner-alpha.json");
    let beta_file = dir.path().join("owner-beta.json");
    let alpha_pub =
        bcode_feedback::remote::write_device_file(&alpha_file, "https://a.example", "owner")
            .unwrap();
    let beta_pub =
        bcode_feedback::remote::write_device_file(&beta_file, "https://b.example", "owner")
            .unwrap();

    let beta_hits = Arc::new(AtomicUsize::new(0));
    let alpha_store = Arc::new(Mutex::new(
        bcode_feedback::FeedbackStore::open_in_state_dir(&dir.path().join("store-alpha")).unwrap(),
    ));
    let beta_store = Arc::new(Mutex::new(
        bcode_feedback::FeedbackStore::open_in_state_dir(&dir.path().join("store-beta")).unwrap(),
    ));
    let (alpha_origin, alpha_server) =
        start_test_standalone_server(&rt, Arc::clone(&alpha_store), alpha_pub, None);
    let (beta_origin, beta_server) = start_test_standalone_server(
        &rt,
        Arc::clone(&beta_store),
        beta_pub,
        Some(Arc::clone(&beta_hits)),
    );

    let (_plugin_dir, plugin) = plugin();
    let beta_cfg = json!({
        "remote": { "url": beta_origin, "device": beta_file.to_string_lossy() }
    });
    let imported_for_alpha = imported_for_origin_request(&alpha_origin);

    // Collector configured for B must preserve locally for A and never contact B.
    let receipt = service_with_config::<client::ReportEndpoint>(
        &plugin,
        &imported_for_alpha,
        beta_cfg.clone(),
    )
    .unwrap();
    assert_eq!(receipt.state, bcode_feedback_models::ReportState::Received);
    assert!(receipt.message.starts_with("preserved locally for "));
    assert_eq!(beta_hits.load(Ordering::Relaxed), 0);

    let flush_beta: bcode_feedback_models::OutboxFlushResult =
        service_with_config::<client::FlushOutboxEndpoint>(&plugin, &(), beta_cfg).unwrap();
    assert_eq!((flush_beta.sent, flush_beta.pending), (0, 1));
    let query = bcode_feedback_models::FeedbackQuery::default();
    assert_eq!(
        beta_store.lock().unwrap().list(&query).unwrap().items.len(),
        0
    );

    let exported: bcode_feedback_models::ExportReportsPage =
        service::<client::ExportReportsEndpoint>(
            &plugin,
            &bcode_feedback_models::ExportReportsRequest::default(),
        )
        .unwrap();
    assert_eq!(exported.reports.len(), 1);
    assert_eq!(
        exported.reports[0].target_origin.as_deref(),
        Some(alpha_origin.as_str())
    );
    assert_eq!(
        exported.reports[0]
            .transcript
            .as_ref()
            .map(|t| t.text.as_str()),
        Some("CONFIDENTIAL_TRANSCRIPT_FOR_A")
    );

    // Switching collector config back to A delivers the preserved report and transcript to A.
    let alpha_cfg = json!({
        "remote": { "url": alpha_origin, "device": alpha_file.to_string_lossy() }
    });
    let flush_alpha: bcode_feedback_models::OutboxFlushResult =
        service_with_config::<client::FlushOutboxEndpoint>(&plugin, &(), alpha_cfg).unwrap();
    assert_eq!((flush_alpha.sent, flush_alpha.pending), (1, 0));

    let items_alpha = alpha_store.lock().unwrap().list(&query).unwrap();
    assert_eq!(items_alpha.items.len(), 1);
    let full_alpha = alpha_store
        .lock()
        .unwrap()
        .get(items_alpha.items[0].id)
        .unwrap();
    assert_eq!(
        full_alpha.occurrences[0].reporter.machine.as_deref(),
        Some("remote-vm-a")
    );
    assert!(full_alpha.occurrences[0].has_transcript);

    alpha_server.abort();
    beta_server.abort();
}

#[test]
fn unknown_destination_imported_transcript_is_quarantined_locally_and_never_forwarded() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    let dir = tempfile::tempdir().unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();

    let beta_file = dir.path().join("owner-beta.json");
    let beta_pub =
        bcode_feedback::remote::write_device_file(&beta_file, "https://b.example", "owner")
            .unwrap();
    let beta_hits = Arc::new(AtomicUsize::new(0));
    let beta_store = Arc::new(Mutex::new(
        bcode_feedback::FeedbackStore::open_in_state_dir(&dir.path().join("store-beta")).unwrap(),
    ));
    let (beta_origin, beta_server) = start_test_standalone_server(
        &rt,
        Arc::clone(&beta_store),
        beta_pub,
        Some(Arc::clone(&beta_hits)),
    );

    let (_plugin_dir, plugin) = plugin();
    let beta_cfg = json!({
        "remote": { "url": beta_origin, "device": beta_file.to_string_lossy() }
    });
    let mut legacy_unknown = imported_for_origin_request("https://unused.example");
    legacy_unknown.target_origin = None;
    legacy_unknown.destination_unknown = true;
    legacy_unknown.delivery_id = Some("legacy-unknown-1".into());
    legacy_unknown.transcript = Some(bcode_feedback_models::OccurrenceTranscript::new(
        "QUARANTINED_UNKNOWN_DESTINATION_TRANSCRIPT".into(),
        false,
        Some(1),
    ));

    // Submitting an unknown-destination imported report while remote B is active must NEVER contact
    // B and must preserve it locally in quarantined outbox state.
    let receipt =
        service_with_config::<client::ReportEndpoint>(&plugin, &legacy_unknown, beta_cfg.clone())
            .unwrap();
    assert_eq!(receipt.state, bcode_feedback_models::ReportState::Received);
    assert!(
        receipt
            .message
            .starts_with("preserved locally (unknown destination, "),
        "{}",
        receipt.message
    );
    assert_eq!(beta_hits.load(Ordering::Relaxed), 0);

    // Flushing against B must send 0 and keep it quarantined (not pending).
    let flushed: bcode_feedback_models::OutboxFlushResult =
        service_with_config::<client::FlushOutboxEndpoint>(&plugin, &(), beta_cfg).unwrap();
    assert_eq!(
        (flushed.sent, flushed.pending, flushed.quarantined),
        (0, 0, 1)
    );
    assert_eq!(
        beta_store
            .lock()
            .unwrap()
            .list(&bcode_feedback_models::FeedbackQuery::default())
            .unwrap()
            .items
            .len(),
        0
    );

    // Local export still retains the quarantined transcript and marks destination_unknown = true.
    let exported: bcode_feedback_models::ExportReportsPage =
        service::<client::ExportReportsEndpoint>(
            &plugin,
            &bcode_feedback_models::ExportReportsRequest::default(),
        )
        .unwrap();
    assert_eq!(exported.reports.len(), 1);
    assert_eq!(exported.reports[0].target_origin, None);
    assert!(exported.reports[0].destination_unknown);
    assert_eq!(
        exported.reports[0]
            .transcript
            .as_ref()
            .map(|t| t.text.as_str()),
        Some("QUARANTINED_UNKNOWN_DESTINATION_TRANSCRIPT")
    );

    beta_server.abort();
}

#[test]
fn configured_machine_alias_uses_canonical_device_identity_in_offline_outbox() {
    let (dir, plugin) = plugin();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let origin = format!("http://{addr}");

    let device_file = dir.path().join("vm-canonical.json");
    let _pub_key =
        bcode_feedback::remote::write_device_file(&device_file, &origin, "vm-canonical").unwrap();

    // Machine config specifies an alias ("friendly-alias") that differs from the registered
    // DeviceFile identity ("vm-canonical").
    let cfg = json!({
        "machine": "friendly-alias",
        "remote": {
            "url": origin,
            "device": device_file.to_string_lossy(),
        }
    });
    let mut req = bcode_feedback_models::ReportFeedbackRequest {
        report: bcode_feedback_models::AgentReport {
            app: "bcode".into(),
            title: "offline bug with alias".into(),
            what_happened: "failed while broker was offline".into(),
            expected: None,
            impact: None,
            evidence: None,
            area: None,
            fingerprint: Some("tool_error:alias:offline".into()),
        },
        reporter: bcode_feedback_models::Reporter::new(bcode_feedback_models::ReporterKind::Agent),
        delivery_id: Some("alias-del-1".into()),
        transcript: Some(bcode_feedback_models::OccurrenceTranscript::new(
            "alias offline transcript".into(),
            false,
            Some(1),
        )),
        reported_at_ms: Some(12_345),
        imported: false,
        target_origin: None,
        destination_unknown: false,
        session_authority: None,
    };
    req.reporter.machine = Some("friendly-alias".into());

    let receipt = service_with_config::<client::ReportEndpoint>(&plugin, &req, cfg).unwrap();
    assert_eq!(receipt.state, bcode_feedback_models::ReportState::Received);
    assert!(receipt.message.contains("queued locally (offline)"));

    let exported: bcode_feedback_models::ExportReportsPage =
        service::<client::ExportReportsEndpoint>(
            &plugin,
            &bcode_feedback_models::ExportReportsRequest::default(),
        )
        .unwrap();
    assert_eq!(exported.reports.len(), 1);
    assert_eq!(
        exported.reports[0].reporter.machine.as_deref(),
        Some("vm-canonical"),
        "offline outbox report must carry canonical DeviceFile identity, not differing config alias"
    );
    assert_eq!(
        exported.reports[0]
            .transcript
            .as_ref()
            .map(|t| t.text.as_str()),
        Some("alias offline transcript")
    );
}

fn start_registered_test_server(
    rt: &tokio::runtime::Runtime,
    addr: std::net::SocketAddr,
    origin: String,
    store: std::sync::Arc<std::sync::Mutex<bcode_feedback::FeedbackStore>>,
    owner_pub: String,
    machines: &[(&str, String)],
) -> tokio::task::JoinHandle<()> {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    let listener = rt.block_on(tokio::net::TcpListener::bind(addr)).unwrap();
    let auth = Arc::new(
        bcode_feedback::http_server::StandaloneAuth::open(
            origin,
            BTreeMap::from([("owner".to_owned(), owner_pub)]),
            None,
            None,
            Arc::new(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs())
            }),
        )
        .unwrap(),
    );
    for (name, public_key) in machines {
        auth.register_machine(
            name,
            bcode_feedback::http_server::StandaloneMachine {
                public_key: public_key.clone(),
                expires_at: None,
            },
        )
        .unwrap();
    }
    let app = bcode_feedback::http_server::standalone_router(
        store,
        bcode_feedback::http_server::FeedbackHttpOptions::default(),
        auth,
        bcode_feedback::http_server::system_clock_ms(),
    );
    rt.spawn(async move {
        let _ = axum::serve(listener, app).await;
    })
}

fn direct_third_machine_request() -> bcode_feedback_models::ReportFeedbackRequest {
    bcode_feedback_models::ReportFeedbackRequest {
        report: bcode_feedback_models::AgentReport {
            app: "bcode".into(),
            title: "direct report with explicit third machine".into(),
            what_happened: "queued offline before collector pull and source flush".into(),
            expected: None,
            impact: None,
            evidence: None,
            area: None,
            fingerprint: Some("tool_error:third_machine:offline".into()),
        },
        reporter: bcode_feedback_models::Reporter {
            machine: Some("third-machine".into()),
            collected_by: Some("stale-collector".into()),
            session_id: Some("00000000-0000-0000-0000-000000000099".into()),
            ..bcode_feedback_models::Reporter::new(bcode_feedback_models::ReporterKind::Agent)
        },
        delivery_id: Some("third-machine-del-1".into()),
        transcript: Some(bcode_feedback_models::OccurrenceTranscript::new(
            "third machine canonicalized transcript".into(),
            false,
            Some(1),
        )),
        reported_at_ms: Some(23_456),
        imported: false,
        target_origin: None,
        destination_unknown: false,
        session_authority: None,
    }
}

#[test]
fn foreign_direct_machine_guard_distinguishes_local_alias_and_third_party() {
    assert!(crate::Feedback::is_foreign_direct_machine(
        Some("third-machine"),
        Some("vm-canonical"),
        Some("friendly-alias"),
        Some("vm-canonical"),
    ));
    assert!(!crate::Feedback::is_foreign_direct_machine(
        Some("friendly-alias"),
        Some("vm-canonical"),
        Some("friendly-alias"),
        Some("vm-canonical"),
    ));
    assert!(!crate::Feedback::is_foreign_direct_machine(
        Some("vm-canonical"),
        Some("vm-canonical"),
        Some("friendly-alias"),
        Some("vm-canonical"),
    ));
    assert!(!crate::Feedback::is_foreign_direct_machine(
        None,
        Some("vm-canonical"),
        Some("friendly-alias"),
        Some("vm-canonical"),
    ));
}

fn assert_single_canonical_occurrence(
    shared_store: &std::sync::Mutex<bcode_feedback::FeedbackStore>,
    item_id: bcode_feedback_models::FeedbackId,
    expected_machine: &str,
    expected_collector: &str,
    expected_tx: &str,
) {
    let (item, tx) = {
        let store = shared_store.lock().unwrap();
        let item = store.get(item_id).unwrap();
        let tx = store
            .get_transcript(&bcode_feedback_models::GetTranscriptRequest {
                item: item_id,
                occurrence: item.occurrences[0].id,
            })
            .unwrap();
        drop(store);
        (item, tx)
    };
    assert_eq!(item.occurrences.len(), 1);
    assert_eq!(item.occurrences[0].repeat_count, 1);
    assert_eq!(
        item.occurrences[0].reporter.machine.as_deref(),
        Some(expected_machine)
    );
    assert_eq!(
        item.occurrences[0].reporter.collected_by.as_deref(),
        Some(expected_collector)
    );
    assert_eq!(tx.text, expected_tx);
}

fn exported_entry_as_import(
    entry: bcode_feedback_models::ExportedReport,
) -> bcode_feedback_models::ReportFeedbackRequest {
    bcode_feedback_models::ReportFeedbackRequest {
        report: entry.report,
        reporter: entry.reporter,
        delivery_id: entry.delivery_id,
        transcript: entry.transcript,
        reported_at_ms: Some(entry.at_ms),
        imported: true,
        target_origin: entry.target_origin,
        destination_unknown: entry.destination_unknown,
        session_authority: entry.session_authority,
    }
}

fn write_canonical_test_devices(
    dir: &std::path::Path,
    origin: &str,
) -> (
    (std::path::PathBuf, String),
    (std::path::PathBuf, String),
    (std::path::PathBuf, String),
) {
    let owner_file = dir.join("owner.json");
    let source_file = dir.join("vm-canonical.json");
    let collector_file = dir.join("collector-vm.json");
    let owner_pub =
        bcode_feedback::remote::write_device_file(&owner_file, origin, "owner").unwrap();
    let source_pub =
        bcode_feedback::remote::write_device_file(&source_file, origin, "vm-canonical").unwrap();
    let collector_pub =
        bcode_feedback::remote::write_device_file(&collector_file, origin, "collector-vm").unwrap();
    (
        (owner_file, owner_pub),
        (source_file, source_pub),
        (collector_file, collector_pub),
    )
}

#[test]
fn explicit_third_machine_on_direct_report_canonicalizes_and_deduplicates_across_pull_and_flush() {
    use std::sync::{Arc, Mutex};

    let dir = tempfile::tempdir().unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();

    // Reserve a loopback address, then drop the listener so the initial direct report hits
    // connection-refused (offline) and queues in the source plugin's local outbox.
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = probe.local_addr().unwrap();
    drop(probe);
    let origin = format!("http://{addr}");
    let ((_, owner_pub), (source_file, source_pub), (collector_file, collector_pub)) =
        write_canonical_test_devices(dir.path(), &origin);

    let (_plugin_dir, source_plugin) = plugin();
    let source_cfg = json!({
        "machine": "friendly-alias",
        "include_transcript": true,
        "remote": { "url": origin, "device": source_file.to_string_lossy() }
    });

    // 1. Direct request with an explicit third machine queues offline under canonical identity.
    let mut direct_third = direct_third_machine_request();
    let queued = service_with_config::<client::ReportEndpoint>(
        &source_plugin,
        &direct_third,
        source_cfg.clone(),
    )
    .unwrap();
    assert_eq!(queued.state, bcode_feedback_models::ReportState::Received);
    assert!(queued.message.contains("queued locally (offline)"));

    let exported: bcode_feedback_models::ExportReportsPage =
        service::<client::ExportReportsEndpoint>(
            &source_plugin,
            &bcode_feedback_models::ExportReportsRequest::default(),
        )
        .unwrap();
    assert_eq!(exported.reports.len(), 1);
    let entry = exported.reports.into_iter().next().unwrap();
    assert_eq!(entry.reporter.machine.as_deref(), Some("vm-canonical"));
    assert_eq!(entry.reporter.collected_by, None);

    // 2. Start live server, collector imports (`imported: true`), then source flushes directly.
    let shared_store = Arc::new(Mutex::new(
        bcode_feedback::FeedbackStore::open_in_state_dir(&dir.path().join("shared-store")).unwrap(),
    ));
    let server = start_registered_test_server(
        &rt,
        addr,
        origin.clone(),
        Arc::clone(&shared_store),
        owner_pub,
        &[
            ("vm-canonical", source_pub),
            ("collector-vm", collector_pub),
        ],
    );
    let collector_client = bcode_feedback::remote::RemoteFeedbackClient::new(
        bcode_feedback::remote::RemoteFeedbackConfig {
            url: origin,
            auth: bcode_feedback::remote::RemoteFeedbackAuth::DeviceFile(collector_file),
            machine: None,
        },
    )
    .unwrap();

    let pull_receipt = collector_client
        .report(&exported_entry_as_import(entry))
        .unwrap();
    assert_eq!(
        (pull_receipt.state, pull_receipt.replayed),
        (bcode_feedback_models::ReportState::Filed, false)
    );
    let item_id = pull_receipt.item.expect("item filed");

    let flushed: bcode_feedback_models::OutboxFlushResult =
        service_with_config::<client::FlushOutboxEndpoint>(&source_plugin, &(), source_cfg)
            .unwrap();
    assert_eq!((flushed.sent, flushed.pending, flushed.failed), (1, 0, 0));
    assert_single_canonical_occurrence(
        &shared_store,
        item_id,
        "vm-canonical",
        "collector-vm",
        "third machine canonicalized transcript",
    );

    // 3. Genuine imported (`imported: true`) provenance naming `third-machine` stays intact.
    direct_third.imported = true;
    direct_third.delivery_id = Some("third-machine-imported-1".into());
    direct_third.reporter.machine = Some("third-machine".into());
    direct_third.reporter.collected_by = None;
    direct_third.report.fingerprint = Some("tool_error:third_machine:imported".into());
    let imported_item_id = collector_client
        .report(&direct_third)
        .unwrap()
        .item
        .unwrap();
    assert_single_canonical_occurrence(
        &shared_store,
        imported_item_id,
        "third-machine",
        "collector-vm",
        "third machine canonicalized transcript",
    );

    server.abort();
}

fn start_mock_older_remote_server(
    rt: &tokio::runtime::Runtime,
    local_auth: &str,
) -> (String, tokio::task::JoinHandle<()>) {
    use axum::{Json, Router, routing::post};
    use bcode_feedback_models::{
        FeedbackId, ReportId, ReportNotice, StartedAdjudication, StartedTriage,
    };

    let triages: Vec<StartedTriage> = [
        (1, "s-legacy", "t-legacy", None),
        (2, "s-foreign", "t-foreign", Some("store-foreign")),
        (3, "s-own", "t-own", Some(local_auth)),
    ]
    .into_iter()
    .map(|(id, session_id, turn_id, auth)| StartedTriage {
        id: FeedbackId(id),
        generation: 1,
        session_id: session_id.into(),
        turn_id: turn_id.into(),
        session_authority: auth.map(str::to_owned),
    })
    .collect();
    let batches: Vec<StartedAdjudication> = [
        ("r-1", "s-legacy", "t-legacy", None),
        ("r-2", "s-foreign", "t-foreign", Some("store-foreign")),
        ("r-3", "s-own", "t-own", Some(local_auth)),
    ]
    .into_iter()
    .map(|(key, session_id, turn_id, auth)| StartedAdjudication {
        key: key.into(),
        session_id: session_id.into(),
        turn_id: turn_id.into(),
        session_authority: auth.map(str::to_owned),
    })
    .collect();
    let notices: Vec<ReportNotice> = [
        (1, "s-legacy", "remote-vm", None, "legacy"),
        (
            2,
            "s-foreign",
            "other-owner",
            Some("store-foreign"),
            "foreign",
        ),
        (3, "s-own", "this-owner", Some(local_auth), "own"),
    ]
    .into_iter()
    .map(|(id, session_id, machine, auth, text)| ReportNotice {
        report: ReportId(id),
        session_id: session_id.into(),
        machine: Some(machine.into()),
        session_authority: auth.map(str::to_owned),
        text: text.into(),
    })
    .collect();
    rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route(
                "/v1/feedback/triage/started-list",
                post(move || std::future::ready(Json(triages.clone()))),
            )
            .route(
                "/v1/feedback/adjudication/started-list",
                post(move || std::future::ready(Json(batches.clone()))),
            )
            .route(
                "/v1/feedback/notices/pending",
                post(move || std::future::ready(Json(notices.clone()))),
            );
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (origin, handle)
    })
}

#[test]
fn remote_older_server_unattributed_or_foreign_responses_are_suppressed_fail_closed() {
    use bcode_feedback_models::{
        FeedbackId, NoticeQuery, ReportId, ReportNotice, StartedAdjudication, StartedTriage,
        StartedTriageQuery,
    };

    let (dir, plugin) = plugin();
    let local_auth = plugin.local_session_authority().unwrap();
    let token_file = dir.path().join("owner.token");
    std::fs::write(&token_file, "test-owner-token\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let (origin, server) = start_mock_older_remote_server(&rt, &local_auth);

    let cfg = json!({
        "remote": {
            "url": origin,
            "token_file": token_file.to_string_lossy(),
        }
    });
    let triages: Vec<StartedTriage> = service_with_config::<client::StartedTriagesEndpoint>(
        &plugin,
        &StartedTriageQuery {
            limit: 16,
            session_authority: None,
        },
        cfg.clone(),
    )
    .unwrap();
    assert_eq!(triages.len(), 1);
    assert_eq!(triages[0].id, FeedbackId(3));

    let batches: Vec<StartedAdjudication> =
        service_with_config::<client::StartedAdjudicationsEndpoint>(
            &plugin,
            &StartedTriageQuery {
                limit: 16,
                session_authority: None,
            },
            cfg.clone(),
        )
        .unwrap();
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].key, "r-3");

    let notices: Vec<ReportNotice> = service_with_config::<client::PendingNoticesEndpoint>(
        &plugin,
        &NoticeQuery {
            limit: 16,
            session_authority: None,
        },
        cfg,
    )
    .unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].report, ReportId(3));

    server.abort();
}

#[test]
fn local_imported_report_with_colliding_session_never_delivers_notice() {
    let (_dir, plugin) = plugin();
    let imported = bcode_feedback_models::ReportFeedbackRequest {
        report: bcode_feedback_models::AgentReport {
            app: "bcode".into(),
            title: "imported colliding session failure".into(),
            what_happened: "imported from remote VM with colliding session ID".into(),
            expected: None,
            impact: None,
            evidence: None,
            area: None,
            fingerprint: Some("tool_error:local_import:collide".into()),
        },
        reporter: bcode_feedback_models::Reporter {
            session_id: Some("local-session-id".into()),
            machine: Some("remote-vm".into()),
            ..bcode_feedback_models::Reporter::new(bcode_feedback_models::ReporterKind::Agent)
        },
        delivery_id: Some("import-collide-1".into()),
        transcript: None,
        reported_at_ms: Some(1_000),
        imported: true,
        target_origin: None,
        destination_unknown: false,
        session_authority: None,
    };
    let receipt = service::<client::ReportEndpoint>(&plugin, &imported).unwrap();
    assert_eq!(receipt.state, bcode_feedback_models::ReportState::Filed);

    let notices = service::<client::PendingNoticesEndpoint>(
        &plugin,
        &bcode_feedback_models::NoticeQuery {
            limit: 16,
            session_authority: None,
        },
    )
    .unwrap();
    assert!(
        notices.is_empty(),
        "imported remote report must never surface as a local session notice: {notices:?}"
    );
}
