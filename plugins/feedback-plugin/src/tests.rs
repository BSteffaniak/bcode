use bcode_feedback_models::contract::client;
use bcode_feedback_models::wire::{Operation, Wire as _};
use bcode_feedback_models::{
    Actor, AppRepository, AppRepositoryRequest, Facet, FeedbackItem, FeedbackPage, FeedbackStatus,
    NoteFeedbackRequest, RecordFeedbackRequest, ResolveFeedbackRequest, SetFeedbackStatusRequest,
};
use bcode_plugin_sdk::prelude::*;
use bcode_tool::{ToolInvocationRequest, ToolInvocationResponse};
use serde_json::{Value, json};

use crate::FeedbackPlugin;

fn context(
    interface_id: &str,
    operation: &str,
    payload: &impl serde::Serialize,
) -> NativeServiceContext {
    context_with_config(interface_id, operation, payload, Value::Null)
}

fn context_with_config(
    interface_id: &str,
    operation: &str,
    payload: &impl serde::Serialize,
    config: Value,
) -> NativeServiceContext {
    NativeServiceContext {
        plugin_id: crate::PLUGIN_ID.into(),
        request: if interface_id == bcode_tool::contract::INTERFACE_ID_STR {
            tool_frame(operation, serde_json::to_value(payload).unwrap())
        } else {
            ServiceRequest {
                interface_id: interface_id.into(),
                operation: operation.into(),
                payload: serde_json::to_vec(payload).unwrap(),
            }
        },
        config: bcode_plugin_sdk::PluginConfigContext {
            config,
            ..Default::default()
        },
        events: bcode_plugin_sdk::ServiceEventEmitter::default(),
        cancellation: bcode_plugin_sdk::ServiceCancellation::default(),
        bridge: bcode_plugin_sdk::ServiceBridge::default(),
        transient_progress_limits: bcode_plugin_sdk::TransientProgressLimits::default(),
    }
}

/// The generated tool contract's request frame for `operation`.
fn tool_frame(operation: &str, payload: Value) -> ServiceRequest {
    use bcode_plugin_sdk::tool_service;
    if operation == bcode_tool::contract::OP_LIST_TOOLS.as_str() {
        tool_service::list_tools_request()
    } else if operation == bcode_tool::contract::OP_PREPARE_TOOL.as_str() {
        tool_service::prepare_tool_request(serde_json::from_value(payload).unwrap())
    } else {
        tool_service::invoke_tool_request(serde_json::from_value(payload).unwrap())
    }
    .unwrap()
}

fn invocation(response: &ServiceResponse) -> ToolInvocationResponse {
    decode_endpoint_response::<bcode_tool::contract::client::InvokeToolEndpoint>(response).unwrap()
}

/// `E`'s checked request frame carrying the domain request `payload` is the JSON of.
fn feedback_request<E: Operation>(payload: &impl serde::Serialize) -> ServiceRequest
where
    E::Asked: serde::de::DeserializeOwned,
{
    let asked: E::Asked = serde_json::from_value(serde_json::to_value(payload).unwrap()).unwrap();
    bcode_plugin_sdk::endpoint_request::<E>(&E::request(asked)).unwrap()
}

fn feedback_context<E: Operation>(
    payload: &impl serde::Serialize,
    config: Value,
) -> NativeServiceContext
where
    E::Asked: serde::de::DeserializeOwned,
{
    let mut context = context_with_config("unused", "unused", &(), config);
    context.request = feedback_request::<E>(payload);
    context
}

/// The domain answer `E`'s checked response frame carries.
fn answer<E: Operation>(response: &ServiceResponse) -> E::Answer {
    E::Answer::from_wire(decode_endpoint_response::<E>(response).unwrap()).unwrap()
}

fn service<E: Operation>(
    plugin: &mut FeedbackPlugin,
    payload: &impl serde::Serialize,
) -> Result<E::Answer, String>
where
    E::Asked: serde::de::DeserializeOwned,
{
    let response = plugin.invoke_service(feedback_context::<E>(payload, Value::Null));
    match response.error {
        Some(error) => Err(error.code),
        None => Ok(answer::<E>(&response)),
    }
}

fn tool(plugin: &mut FeedbackPlugin, name: &str, arguments: Value) -> ToolInvocationResponse {
    tool_with_config(plugin, name, arguments, Value::Null)
}

fn tool_with_config(
    plugin: &mut FeedbackPlugin,
    name: &str,
    arguments: Value,
    config: Value,
) -> ToolInvocationResponse {
    let response = plugin.invoke_service(context_with_config(
        bcode_tool::contract::INTERFACE_ID_STR,
        bcode_tool::contract::OP_INVOKE_TOOL.as_str(),
        &ToolInvocationRequest {
            tool_call_id: "call".into(),
            name: name.into(),
            arguments,
            preparation_descriptor: Value::Null,
        },
        config,
    ));
    assert!(response.error.is_none(), "tool transport failed");
    invocation(&response)
}

fn plugin() -> (tempfile::TempDir, FeedbackPlugin) {
    let dir = tempfile::tempdir().unwrap();
    let plugin = FeedbackPlugin::with_state_dir(dir.path().to_owned());
    (dir, plugin)
}

fn record_sensitive(plugin: &mut FeedbackPlugin) -> FeedbackItem {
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
    let (_dir, mut plugin) = plugin();
    let item = record_sensitive(&mut plugin);

    let read: FeedbackItem =
        service::<client::GetEndpoint>(&mut plugin, &json!({"id": item.id})).unwrap();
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
        let result = tool(&mut plugin, name, arguments);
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
    let read = tool(
        &mut plugin,
        "feedback.get",
        json!({"id": item.id.to_string()}),
    );
    assert!(
        read.output.contains("postgres"),
        "feedback.get dropped a public facet"
    );
}

#[test]
fn agent_tools_triage_and_resolve_but_cannot_verify() {
    let (_dir, mut plugin) = plugin();
    let item = record_sensitive(&mut plugin);
    let id = item.id.to_string();

    let triaged = tool(
        &mut plugin,
        "feedback.triage",
        json!({"id": id, "title": "Copy fails for postgres results", "category": "bug",
               "severity": "high", "tags": ["clipboard"]}),
    );
    assert!(!triaged.is_error, "{}", triaged.output);

    let resolved = tool(
        &mut plugin,
        "feedback.set_status",
        json!({"id": id, "status": "agent_resolved", "note": "Handled the error", "commits": ["abc123"]}),
    );
    assert!(!resolved.is_error, "{}", resolved.output);

    let verify = tool(
        &mut plugin,
        "feedback.set_status",
        json!({"id": id, "status": "verified"}),
    );
    assert!(verify.is_error, "agents must not verify");

    let page: FeedbackPage =
        service::<client::ListFeedbackEndpoint>(&mut plugin, &json!({"limit": 10})).unwrap();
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
    let (_dir, mut plugin) = plugin();
    let item = record_sensitive(&mut plugin);
    let verified: FeedbackItem = service::<client::SetStatusEndpoint>(
        &mut plugin,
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
    let (_dir, mut plugin) = plugin();
    let item = record_sensitive(&mut plugin);
    let noted: FeedbackItem = service::<client::AgentNoteEndpoint>(
        &mut plugin,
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
        &mut plugin,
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
    let resolved: FeedbackItem = service::<client::ResolveEndpoint>(&mut plugin, &resolve).unwrap();
    assert_eq!(resolved.status, FeedbackStatus::AgentResolved);
    let change = resolved.status_change.unwrap();
    assert_eq!(
        (change.by, change.session_id.as_deref()),
        (Actor::Agent, Some("run-1"))
    );

    // Once the person verified it, an agent cannot change it.
    let _: FeedbackItem = service::<client::SetStatusEndpoint>(
        &mut plugin,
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
        service::<client::ResolveEndpoint>(&mut plugin, &resolve).unwrap_err(),
        "forbidden"
    );

    let other = record_sensitive(&mut plugin);
    let response = plugin.invoke_service(feedback_context::<client::ResolveEndpoint>(
        &ResolveFeedbackRequest {
            id: other.id,
            ..resolve
        },
        json!({"agent_resolution": "disabled"}),
    ));
    assert_eq!(response.error.unwrap().code, "forbidden");
}

#[test]
fn configuration_can_withhold_agent_resolution() {
    let (_dir, mut plugin) = plugin();
    let item = record_sensitive(&mut plugin);
    let result = tool_with_config(
        &mut plugin,
        "feedback.set_status",
        json!({"id": item.id.to_string(), "status": "agent_resolved"}),
        json!({"agent_resolution": "disabled"}),
    );
    assert!(result.is_error);
}

#[test]
fn configuration_maps_applications_to_repositories() {
    let (_dir, mut plugin) = plugin();
    let config = json!({"repos": {"bmux": " ~/src/bmux ", "blank": ""}});
    let mut repository = |app: &str| -> AppRepository {
        let response = plugin.invoke_service(feedback_context::<client::AppRepositoryEndpoint>(
            &AppRepositoryRequest { app: app.into() },
            config.clone(),
        ));
        assert!(response.error.is_none(), "{:?}", response.error);
        answer::<client::AppRepositoryEndpoint>(&response)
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
    let (_dir, mut plugin) = plugin();
    let mut policy = |config: serde_json::Value| -> IncompatibleIntake {
        let response = plugin.invoke_service(feedback_context::<client::IntakePolicyEndpoint>(
            &(),
            config,
        ));
        assert!(response.error.is_none(), "{:?}", response.error);
        answer::<client::IntakePolicyEndpoint>(&response).incompatible_intake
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
    let (_dir, mut plugin) = plugin();
    let result = tool(
        &mut plugin,
        "feedback.get",
        json!({"id": "fb-1", "extra": true}),
    );
    assert!(result.is_error);
    let result = tool(
        &mut plugin,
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
    let (_dir, mut plugin) = plugin();
    let recorded = tool(
        &mut plugin,
        "feedback.record",
        json!({
            "app": "bcode",
            "text": "slow",
            "facets": [{"key": "bcode.model", "value": "gpt-6-luna"}]
        }),
    );
    assert!(!recorded.is_error, "{}", recorded.output);
    let found = tool(
        &mut plugin,
        "feedback.search",
        json!({"facets": [{"key": "bcode.model", "value": "gpt-6-luna"}]}),
    );
    assert!(!found.is_error, "{}", found.output);
    let found: Value = serde_json::from_str(&found.output).unwrap();
    assert_eq!(found["items"].as_array().unwrap().len(), 1);
    let missing = tool(
        &mut plugin,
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
    let mut plugin = FeedbackPlugin::with_state_dir(dir.path().to_owned());
    let item: FeedbackItem = service::<client::RecordForTriageEndpoint>(
        &mut plugin,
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
        &mut plugin,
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
        &mut plugin,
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
    let again: FeedbackItem = service::<client::RequestTriageEndpoint>(
        &mut plugin,
        &RequestTriageRequest { id: item.id },
    )
    .unwrap();
    assert_eq!(state(&again), Some(TriageDispatchState::Queued));

    let invalid = service::<client::RecordForTriageEndpoint>(
        &mut plugin,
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
    let (dir, mut plugin) = plugin();
    let item = record_sensitive(&mut plugin);
    let edited: FeedbackItem = service::<client::EditEndpoint>(
        &mut plugin,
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
        &mut plugin,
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
    let updated: FeedbackItem = service::<client::UpdateEndpoint>(&mut plugin, &update).unwrap();
    assert_eq!(updated.headline(), "Person's title");

    let log = dir.path().join("server.log");
    std::fs::write(&log, "panic at line 3").unwrap();
    let attached = tool(
        &mut plugin,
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
        &mut plugin,
        "feedback.note",
        json!({ "id": item.id.to_string(), "text": "the panic comes from the parser" }),
    );
    assert!(!noted.is_error, "{}", noted.output);
    let read = tool(
        &mut plugin,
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
        &mut plugin,
        &DetachFeedbackRequest {
            id: item.id,
            ordinal: 1,
            actor: Actor::Agent,
        },
    )
    .unwrap();
    assert_eq!(detached.attachments.len(), 0);
}

fn prepare_report(
    plugin: &mut FeedbackPlugin,
    host_context: Vec<bcode_tool::ToolHostContextEntry>,
) -> Value {
    let arguments = json!({"title": "page_create was not offered", "what_happened": "missing"});
    let response = plugin.invoke_service(context(
        bcode_tool::contract::INTERFACE_ID_STR,
        bcode_tool::contract::OP_PREPARE_TOOL.as_str(),
        &bcode_tool::ToolPreparationRequest {
            invocation: bcode_tool::ToolInvocationDescriptor {
                invocation_id: "call".into(),
                tool_name: "feedback.report".into(),
                arguments,
            },
            host_context,
        },
    ));
    decode_endpoint_response::<bcode_tool::contract::client::PrepareToolEndpoint>(&response)
        .unwrap()
        .descriptor
}

fn report_with(
    plugin: &mut FeedbackPlugin,
    descriptor: Value,
    arguments: Value,
    config: Value,
) -> ToolInvocationResponse {
    let response = plugin.invoke_service(context_with_config(
        bcode_tool::contract::INTERFACE_ID_STR,
        bcode_tool::contract::OP_INVOKE_TOOL.as_str(),
        &ToolInvocationRequest {
            tool_call_id: "call".into(),
            name: "feedback.report".into(),
            arguments,
            preparation_descriptor: descriptor,
        },
        config,
    ));
    invocation(&response)
}

#[test]
fn agent_reports_carry_the_calling_session_model_and_profile_and_return_at_once() {
    let (_dir, mut plugin) = plugin();
    let descriptor = prepare_report(
        &mut plugin,
        vec![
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
        ],
    );
    let arguments = json!({
        "title": "page_create was not offered",
        "what_happened": "The instructions mention page_create but it was not in my tool list.",
        "fingerprint": "missing tool: page_create"
    });
    let first = report_with(
        &mut plugin,
        descriptor.clone(),
        arguments.clone(),
        Value::Null,
    );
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
        service::<client::GetEndpoint>(&mut plugin, &json!({"id": first["item"]})).unwrap();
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
    let again = report_with(&mut plugin, descriptor, arguments, Value::Null);
    let again: Value = serde_json::from_str(&again.output).unwrap();
    assert_eq!(again["state"], "attached");
    assert_eq!(again["item"], first["item"]);
}

#[test]
fn configuration_turns_agent_reports_and_detectors_off_and_sets_caps() {
    let (_dir, mut plugin) = plugin();
    let off = json!({"agent_reports": "off"});
    let listed = plugin.invoke_service(context_with_config(
        bcode_tool::contract::INTERFACE_ID_STR,
        bcode_tool::contract::OP_LIST_TOOLS.as_str(),
        &json!({}),
        off.clone(),
    ));
    let listed =
        decode_endpoint_response::<bcode_tool::contract::client::ListToolsEndpoint>(&listed)
            .unwrap();
    let listed = |name: &str| listed.tools.iter().any(|tool| tool.name == name);
    assert!(!listed("feedback.report"));
    assert!(listed("feedback.adjudicate"));
    let refused = report_with(
        &mut plugin,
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
    };
    let response = plugin.invoke_service(feedback_context::<client::ReportEndpoint>(
        &detector,
        json!({"detectors": "off"}),
    ));
    assert_eq!(response.error.unwrap().code, "forbidden");

    let invalid = plugin.invoke_service(feedback_context::<client::StatsEndpoint>(
        &(),
        json!({"attach_threshold": 0.2, "review_threshold": 0.5}),
    ));
    assert_eq!(invalid.error.unwrap().code, "invalid_config");
    let capped = json!({"max_new_per_session": 0});
    let held = plugin.invoke_service(feedback_context::<client::ReportEndpoint>(
        &detector, capped,
    ));
    let receipt = answer::<client::ReportEndpoint>(&held);
    // A detector report without a session is only held by the daily cap.
    assert_eq!(receipt.state, bcode_feedback_models::ReportState::Filed);
}

#[test]
fn guidance_follows_the_offered_tools_and_the_agent_reports_switch() {
    use bcode_plugin_sdk::prompt_contribution::PromptContributionRequest;
    use bcode_plugin_sdk::prompt_contribution::contract::client::{
        ContributeEndpoint, ContributeRequest,
    };
    let (_dir, mut plugin) = plugin();
    let request = PromptContributionRequest {
        session_id: "s".into(),
        agent_id: Some("build".into()),
        offered_tools: vec!["feedback.report".into()],
        working_directory: None,
        ..Default::default()
    };
    let frame =
        bcode_plugin_sdk::endpoint_request::<ContributeEndpoint>(&ContributeRequest { request })
            .unwrap();
    let mut ask = |config: Value| {
        let mut context = context_with_config("", "", &(), config);
        context.request = frame.clone();
        let response = plugin.invoke_service(context);
        bcode_plugin_sdk::decode_endpoint_response::<ContributeEndpoint>(&response).unwrap()
    };
    assert_eq!(ask(Value::Null).sections.len(), 1);
    assert_eq!(ask(json!({"agent_reports": "off"})).sections, Vec::new());
}

/// Page through every match of `arguments`, returning the listed ids in order.
fn search_all(plugin: &mut FeedbackPlugin, arguments: &Value, cursor: &str) -> Vec<String> {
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
    let (_dir, mut plugin) = plugin();
    let mut expected = Vec::new();
    for n in 0..60 {
        let recorded = tool(
            &mut plugin,
            "feedback.record",
            json!({"app": "bcode", "text": format!("match {n} {}", "long detail ".repeat(300))}),
        );
        let recorded: FeedbackItem = serde_json::from_str(&recorded.output).unwrap();
        expected.push(recorded.id.to_string());
        tool(
            &mut plugin,
            "feedback.record",
            json!({"app": "bcode", "text": format!("other {n}")}),
        );
    }
    let newest = search_all(
        &mut plugin,
        &json!({"text": "match", "limit": 100}),
        "before",
    );
    let mut newest_first = expected.clone();
    newest_first.reverse();
    assert_eq!(newest, newest_first);

    let mut ordered = search_all(
        &mut plugin,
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
