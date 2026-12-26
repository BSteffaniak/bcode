use std::collections::BTreeMap;
use std::time::Instant;

use bcode_config::{TuiDiffViewerConfig, TuiDiffViewerLayout};
use bcode_plugin::PluginPresentationDeclaration;
use bcode_plugin::presentation::PluginFactDeclaration;
use bcode_presentation_policy::models::{FactType, FactValue};
use bcode_session_view_models::{
    ToolInvocationView, ToolInvocationViewStatus, ToolTimingView, TranscriptViewItem,
    TranscriptViewItemId, TranscriptViewItemKind,
};
use bcode_tui_transcript::layout::context::DiffLayout;
use bcode_tui_transcript::navigation::MotionConfig;
use bcode_tui_transcript::units::structure::PluginFactSource;

use super::{DeclaredPluginFacts, diff_viewer_options};
use crate::app::BmuxApp;
use crate::transcript_v2_host::TranscriptV2Host;

fn tool_item(producer: &str, tool: &str, arguments: &str) -> TranscriptViewItem {
    TranscriptViewItem {
        id: TranscriptViewItemId::tool("call"),
        revision: 1,
        sequence: Some(1),
        timestamp_ms: None,
        output_location: None,
        streaming: false,
        kind: TranscriptViewItemKind::ToolInvocation {
            tool: Box::new(ToolInvocationView {
                tool_call_id: "call".to_owned(),
                producer_plugin_id: Some(producer.to_owned()),
                tool_name: Some(tool.to_owned()),
                arguments_json: Some(arguments.to_owned()),
                working_directory: None,
                request_draft: None,
                status: ToolInvocationViewStatus::Finished,
                result_text: None,
                is_error: None,
                result: None,
                presentation: None,
                timing: ToolTimingView {
                    started_at_ms: None,
                    finished_at_ms: None,
                    timeout_ms: None,
                    timed_out: None,
                    duration_ms: None,
                },
            }),
        },
    }
}

fn declarations() -> BTreeMap<String, PluginPresentationDeclaration> {
    let fact = |name: &str, value_type, tool: Option<&str>, argument: &str| PluginFactDeclaration {
        name: name.to_owned(),
        value_type,
        tool: tool.map(str::to_owned),
        schema: None,
        argument: Some(argument.to_owned()),
        payload: None,
    };
    BTreeMap::from([(
        "shell".to_owned(),
        PluginPresentationDeclaration {
            facts: vec![
                fact(
                    "shell.background",
                    FactType::Bool,
                    Some("run"),
                    "background",
                ),
                fact("shell.args", FactType::Int, None, "args"),
                fact(
                    "shell.other_tool",
                    FactType::Bool,
                    Some("other"),
                    "background",
                ),
            ],
            ..PluginPresentationDeclaration::default()
        },
    )])
}

#[test]
fn declared_facts_come_from_the_producing_plugins_arguments() {
    let facts = DeclaredPluginFacts::new(&declarations());
    let item = tool_item("shell", "run", r#"{"background": true, "args": [1, 2, 3]}"#);
    assert_eq!(
        facts.facts(&item, "shell", Some("run")),
        BTreeMap::from([
            ("shell.args".to_owned(), FactValue::Int(3)),
            ("shell.background".to_owned(), FactValue::Bool(true)),
        ])
    );
    assert!(
        facts.facts(&item, "other", Some("run")).is_empty(),
        "another producer's units never carry the facts"
    );
    let invalid = tool_item("shell", "run", "not json");
    assert!(facts.facts(&invalid, "shell", Some("run")).is_empty());
    assert_eq!(
        facts.generation(),
        DeclaredPluginFacts::new(&declarations()).generation(),
        "the generation is deterministic"
    );
    assert_ne!(
        facts.generation(),
        DeclaredPluginFacts::new(&BTreeMap::new()).generation()
    );
}

#[test]
fn diff_options_follow_the_effective_diff_viewer_configuration() {
    let options = diff_viewer_options(TuiDiffViewerConfig {
        layout: TuiDiffViewerLayout::SideBySide,
        side_by_side_breakpoint: 90,
    });
    assert_eq!(options.layout, DiffLayout::SideBySide);
    assert_eq!(options.side_by_side_breakpoint, 90);
}

#[test]
fn render_inputs_are_applied_once_and_follow_changes() {
    let mut app = BmuxApp::new_with_history(None, &[], &[]);
    let mut host = TranscriptV2Host::new();
    let at = Instant::now();
    assert!(host.sync_render_inputs(&mut app, at), "first sync applies");
    assert!(!host.sync_render_inputs(&mut app, at), "unchanged inputs");
    let structure = host.engine().structure().config().key();

    assert!(app.apply_user_structure_rules(vec![
        bcode_presentation_policy::models::PresentationRule::default()
    ]));
    assert!(host.sync_render_inputs(&mut app, at));
    assert_ne!(host.engine().structure().config().key(), structure);

    let mut config = app.tui_config().clone();
    config.reduce_motion = true;
    app.apply_tui_config(config);
    let _ = host.sync_render_inputs(&mut app, at);
    assert_eq!(host.engine().motion(), MotionConfig::INSTANT);

    assert!(host.set_markdown_details("transcript:item:x:details".to_owned(), true));
    assert!(!host.set_markdown_details("transcript:item:x:details".to_owned(), true));
    assert!(host.sync_render_inputs(&mut app, at));
    drop(app);
    assert_eq!(
        host.engine()
            .render_config()
            .markdown
            .details_open
            .get("transcript:item:x:details"),
        Some(&true)
    );
}

#[test]
fn a_child_sessions_depth_reaches_the_structure_rules() {
    let session = bcode_session_models::SessionId::new();
    let parent = bcode_session_models::SessionId::new();
    let mut app = BmuxApp::new_with_history(Some(session), &[], &[]);
    let mut host = TranscriptV2Host::new();
    let at = Instant::now();
    let mut summary = crate::tests::session_summary(session);
    app.apply_session_summary(&summary);
    let _ = host.sync_render_inputs(&mut app, at);
    assert_eq!(host.engine().structure().config().depth, 0);
    assert!(
        app.take_session_depth_request(at).is_none(),
        "a root session"
    );

    summary.parent_id = Some(parent);
    app.apply_session_summary(&summary);
    assert!(host.sync_render_inputs(&mut app, at));
    assert_eq!(
        host.engine().structure().config().depth,
        1,
        "a child is at least one deep before its ancestors are known"
    );
    assert!(matches!(
        app.take_session_depth_request(at),
        Some(crate::effects::TuiEffect::LoadSessionDepth { session_id, parent_id })
            if session_id == session && parent_id == parent
    ));
    assert!(app.take_session_depth_request(at).is_none(), "asked once");

    app.apply_session_depth(parent, 7);
    assert!(!host.sync_render_inputs(&mut app, at), "another session");
    app.apply_session_depth(session, 2);
    assert!(host.sync_render_inputs(&mut app, at));
    assert_eq!(host.engine().structure().config().depth, 2);
    drop(app);
}

#[test]
fn a_failed_depth_lookup_is_retried_a_few_times() {
    let session = bcode_session_models::SessionId::new();
    let mut app = BmuxApp::new_with_history(Some(session), &[], &[]);
    let mut summary = crate::tests::session_summary(session);
    summary.parent_id = Some(bcode_session_models::SessionId::new());
    app.apply_session_summary(&summary);
    let mut now = Instant::now();
    assert!(app.take_session_depth_request(now).is_some());

    let mut retries = 0;
    loop {
        app.session_depth_failed(session, now);
        assert!(app.take_session_depth_request(now).is_none(), "not at once");
        now += std::time::Duration::from_secs(60);
        if app.take_session_depth_request(now).is_none() {
            break;
        }
        retries += 1;
        assert!(retries < 10, "the retries end");
    }
    assert!(retries > 0);
    assert_eq!(app.session_depth(), 1);

    // A lookup that succeeds after a failure is final.
    let mut app = BmuxApp::new_with_history(Some(session), &[], &[]);
    app.apply_session_summary(&summary);
    assert!(app.take_session_depth_request(now).is_some());
    app.session_depth_failed(session, now);
    now += std::time::Duration::from_secs(60);
    assert!(app.take_session_depth_request(now).is_some());
    app.apply_session_depth(session, 2);
    now += std::time::Duration::from_secs(60);
    assert!(app.take_session_depth_request(now).is_none());
    assert_eq!(app.session_depth(), 2);
    drop(app);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_shell_result_header_counts_the_rows_of_the_command() {
    use crate::transcript_v2_host::test_fixtures::{REGION, attached_with_events, event, paint};
    use bcode_session_models::SessionEventKind;
    use bcode_tool::contract::v2::Tool as _;

    let arguments = serde_json::json!({ "command": "seq 3000" });
    let prepared = bcode_shell_plugin::ShellPlugin
        .prepare_tool(
            &bmux_plugin_sdk::author::Call::detached(),
            bcode_tool::ToolPreparationRequest {
                invocation: bcode_tool::ToolInvocationDescriptor {
                    invocation_id: "call".to_owned(),
                    tool_name: "shell.run".to_owned(),
                    arguments: arguments.clone(),
                },
                host_context: Vec::new(),
            },
        )
        .await
        .expect("preparation");
    let response = bcode_shell_plugin::invoke_tool_with_context(
        shell_context(),
        bcode_tool::ToolInvocationRequest {
            tool_call_id: "call".to_owned(),
            name: "shell.run".to_owned(),
            arguments,
            preparation_descriptor: prepared.descriptor,
        },
    )
    .await;
    assert!(!response.is_error, "{}", response.output);
    // The daemon records the result under the session's own type of the same shape.
    let result = serde_json::from_value(serde_json::to_value(&response.result).expect("encodes"))
        .expect("a session result");

    let session = bcode_session_models::SessionId::new();
    let at = Instant::now();
    let events = vec![
        event(
            session,
            1,
            SessionEventKind::ToolCallRequested {
                tool_call_id: "call".to_owned(),
                producer_plugin_id: Some("bcode.shell".to_owned()),
                tool_name: "shell.run".to_owned(),
                arguments_json: r#"{"command":"seq 3000"}"#.to_owned(),
                working_directory: None,
            },
        ),
        event(
            session,
            2,
            SessionEventKind::ToolInvocationResultRecorded {
                record: bcode_session_models::ToolInvocationResultRecord {
                    invocation_id: "call".to_owned(),
                    model_output: response.output,
                    is_error: false,
                    presentation: None,
                    result,
                    content: Vec::new(),
                },
            },
        ),
    ];
    let mut host = attached_with_events(session, events, at);
    let mut app = BmuxApp::new_with_history(Some(session), &[], &[]);
    let rule = serde_json::json!([{ "match": { "kind": "tool" }, "set": {
        "disclosure": "collapsed", "header": { "fields": ["tool", "count"] } } }]);
    assert!(app.apply_user_structure_rules(serde_json::from_value(rule).expect("rule")));
    let _ = host.sync_render_inputs(&mut app, at);
    let painted = paint(&mut host, at, std::time::Duration::ZERO);
    let text = (REGION.y..REGION.bottom())
        .map(|y| painted.row(y))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("3000 lines"), "{text}");
    drop(app);
}

/// A shell invocation without a host, kept from reading the user's configuration.
#[cfg(unix)]
fn shell_context() -> bcode_plugin_sdk::NativeServiceContext {
    use bcode_plugin_sdk::{
        InvocationHostPort, PluginConfigContext, ServiceBridge, ServiceCancellation,
        ServiceEventEmitter, ServiceRequest, TransientProgressLimits,
    };

    bcode_plugin_sdk::NativeServiceContext {
        plugin_id: "bcode.shell".to_owned(),
        request: ServiceRequest {
            interface_id: bcode_tool::contract::INTERFACE_ID_STR.to_owned(),
            operation: bcode_tool::contract::OP_INVOKE_TOOL.as_str().to_owned(),
            payload: Vec::new(),
        },
        config: PluginConfigContext {
            config: serde_json::json!({ "shell": { "env": { "mode": "inherit" } } }),
            ..PluginConfigContext::default()
        },
        events: ServiceEventEmitter::default(),
        cancellation: ServiceCancellation::default(),
        bridge: ServiceBridge::default(),
        host: InvocationHostPort::default(),
        transient_progress_limits: TransientProgressLimits::default(),
    }
}
