//! Feedback through the session bridge: an application records feedback, its own tools are
//! offered to the intake agent, and it attaches what the agent asked for.
//!
//! This is its own test binary because it points the process-wide state location at the
//! test daemon's directory, where the feedback plugin keeps its store.

mod support;

use bcode_session_bridge::models::bcode_feedback_models::{
    AttachFeedbackRequest, AttachmentKind, Facet, FeedbackQuery, RecordFeedbackRequest, TriageState,
};
use bcode_session_bridge::models::{ToolDescriptor, ToolOutcome, ToolPolicy, VersionRange};
use support::{bridge, connect, invocation, start_daemon};

/// Tests that point the process-wide state location at their daemon take turns.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn reports_command(limit: usize) -> bcode_feedback_cli::FeedbackCli {
    bcode_feedback_cli::FeedbackCli {
        command: bcode_feedback_cli::FeedbackCommand::Reports {
            id: None,
            states: Vec::new(),
            session: None,
            limit,
            json: true,
        },
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_reports_command_accepts_64_and_refuses_65_with_the_report_range() {
    let _serial = SERIAL.lock().await;
    let daemon = start_daemon(vec![feedback_plugin()]).await;
    let _state = use_daemon_state(&daemon);
    bcode_feedback_cli::run(reports_command(64), &daemon.client)
        .await
        .expect("64 reports accepted");
    let error = bcode_feedback_cli::run(reports_command(65), &daemon.client)
        .await
        .expect_err("65 reports refused");
    assert_eq!(error, "report limit must be 1-64 (invalid_request)");
    daemon.stop().await;
}

fn capture_tool() -> ToolDescriptor {
    ToolDescriptor {
        name: "test-app.capture".into(),
        description: "Capture the application's recent activity".into(),
        input_schema: serde_json::json!({"type": "object"}),
        policy: ToolPolicy::ReadOnly,
        max_duration_ms: 10_000,
    }
}

fn feedback_plugin() -> (bcode_plugin::StaticBundledPlugin, &'static str) {
    (
        bcode_plugin::StaticBundledPlugin::from_definition(
            include_str!("../../../../plugins/feedback-plugin/bcode-plugin.toml"),
            bcode_feedback_plugin::plugin_definition,
        ),
        "bcode.feedback",
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn an_app_records_feedback_offers_its_tools_to_triage_and_attaches_the_result() {
    let _serial = SERIAL.lock().await;
    let daemon = start_daemon(vec![feedback_plugin()]).await;
    let locations = bcode_config::resolve_state_location_set_with_environment(
        &bcode_config::StateConfig::default(),
        &bcode_config::StateLocationSelection {
            root: Some(daemon.directory.path().join("state")),
            profile: None,
        },
        &bcode_config::ConfigEnvironmentSnapshot::new(
            std::collections::BTreeMap::new(),
            daemon.directory.path().to_path_buf(),
        ),
    )
    .expect("locations");
    let _state = bcode_config::push_process_state_location(locations.primary());

    let (app, mut events) = bridge(&daemon).await;
    app.register_tools("test-app", vec![capture_tool()], Vec::new())
        .await
        .expect("register");

    // The fake model calls whatever tool the message names: here, the app's own tool.
    let submission = app
        .feedback_submit(
            RecordFeedbackRequest {
                app: "test-app".into(),
                text: r#"tool-call test-app.capture {"seconds":3}"#.into(),
                facets: vec![
                    Facet::new("test-app.pane", "2"),
                    Facet {
                        key: "test-app.token".into(),
                        value: "hunter2".into(),
                        sensitive: true,
                    },
                ],
            },
            Some("test-app.capture records the last seconds of the pane.".into()),
            true,
        )
        .await
        .expect("submit");
    assert_eq!(submission.triage_error, None);
    let intake = submission.intake.expect("triage started");
    let item = submission.item;
    assert_eq!(item.app, "test-app");
    assert_eq!(item.triage_state, TriageState::Pending);

    let call = invocation(&mut events).await;
    assert_eq!(call.tool_name, "test-app.capture");
    assert_eq!(
        call.session_id, intake.session_id,
        "the claimed intake session offers the app's tools"
    );
    app.tool_result(
        &call.invocation_id,
        ToolOutcome::Completed {
            content: "captured 3 seconds".into(),
        },
    )
    .await
    .expect("answer");

    let clip = daemon.directory.path().join("clip.txt");
    std::fs::write(&clip, b"MARKER-B\n").expect("clip");
    let attached = app
        .feedback_attach(AttachFeedbackRequest {
            id: item.id,
            source: clip.display().to_string(),
            name: "clip.txt".into(),
            media_type: "text/plain".into(),
            description: Some("the pane around the feedback".into()),
            sensitive: false,
        })
        .await
        .expect("attach");
    assert_eq!(attached.attachments.len(), 1);
    assert_eq!(attached.attachments[0].kind, AttachmentKind::File);
    let state = std::fs::canonicalize(daemon.workspace()).expect("workspace");
    assert!(
        std::path::Path::new(&attached.attachments[0].path).starts_with(&state),
        "the store lives in the daemon's state location: {}",
        attached.attachments[0].path
    );

    let read = app.feedback_get(item.id).await.expect("get");
    assert_eq!(read.attachments, attached.attachments);
    assert!(
        read.facets.iter().any(|facet| facet.value == "hunter2"),
        "the application, acting for the person, sees its own sensitive values"
    );
    let page = app
        .feedback_list(FeedbackQuery {
            app: Some("test-app".into()),
            ..FeedbackQuery::default()
        })
        .await
        .expect("list");
    assert_eq!(page.items.len(), 1);

    // A second submission reuses the same intake session.
    let again = app
        .feedback_submit(
            RecordFeedbackRequest {
                app: "test-app".into(),
                text: "a second, unrelated item".into(),
                facets: Vec::new(),
            },
            None,
            true,
        )
        .await
        .expect("second submit");
    assert_eq!(
        again.intake.map(|intake| intake.session_id),
        Some(intake.session_id)
    );
    daemon.stop().await;
}

/// Point this process's state location at the test daemon's, where the plugin keeps its store.
fn use_daemon_state(daemon: &support::Daemon) -> bcode_config::StateLocationGuard {
    let locations = bcode_config::resolve_state_location_set_with_environment(
        &bcode_config::StateConfig::default(),
        &bcode_config::StateLocationSelection {
            root: Some(daemon.directory.path().join("state")),
            profile: None,
        },
        &bcode_config::ConfigEnvironmentSnapshot::new(
            std::collections::BTreeMap::new(),
            daemon.directory.path().to_path_buf(),
        ),
    )
    .expect("locations");
    bcode_config::push_process_state_location(locations.primary())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_apps_agent_notes_and_resolves_feedback_as_an_agent() {
    use bcode_session_bridge::models::bcode_feedback_models::{
        Actor, FeedbackChange, FeedbackStatus, NoteFeedbackRequest, ResolveFeedbackRequest,
    };
    let _serial = SERIAL.lock().await;
    let daemon = start_daemon(vec![feedback_plugin()]).await;
    let _state = use_daemon_state(&daemon);
    let (app, _events) = bridge(&daemon).await;
    let id = app
        .feedback_record(RecordFeedbackRequest {
            app: "test-app".into(),
            text: "export drops the last row".into(),
            facets: Vec::new(),
        })
        .await
        .expect("record")
        .item
        .id;

    let noted = app
        .feedback_agent_note(NoteFeedbackRequest {
            id,
            actor: Actor::User,
            text: "off-by-one in the paging loop".into(),
            retriage: false,
        })
        .await
        .expect("agent note");
    let note = noted.history.last().expect("note event");
    assert_eq!(note.by, Actor::Agent, "an agent note is the agent's");
    assert!(matches!(&note.change, FeedbackChange::Note { text } if text.contains("off-by-one")));

    let resolved = app
        .feedback_resolve(ResolveFeedbackRequest {
            id,
            note: "fixed the loop bound; export a 3-row table to verify".into(),
            session_id: Some("claude-code-run-7".into()),
            commits: vec!["abc1234".into()],
        })
        .await
        .expect("resolve");
    assert_eq!(resolved.status, FeedbackStatus::AgentResolved);
    let change = resolved.status_change.expect("status change");
    assert_eq!(change.by, Actor::Agent);
    assert_eq!(change.session_id.as_deref(), Some("claude-code-run-7"));
    assert_eq!(change.commits, vec!["abc1234".to_owned()]);
    let inbox = app
        .feedback_list(FeedbackQuery {
            statuses: [FeedbackStatus::AgentResolved].into(),
            ..FeedbackQuery::default()
        })
        .await
        .expect("list");
    assert_eq!(inbox.items.len(), 1, "it waits for the person to verify");

    let empty = app
        .feedback_resolve(ResolveFeedbackRequest {
            id,
            note: " ".into(),
            session_id: None,
            commits: Vec::new(),
        })
        .await
        .expect_err("a resolution says how");
    assert!(empty.to_string().contains("invalid_request"), "{empty}");
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_feedback_requests_need_protocol_four() {
    use bcode_session_bridge::models::bcode_feedback_models::{FeedbackId, ResolveFeedbackRequest};
    let daemon = start_daemon(Vec::new()).await;
    let (app, _events) = connect(&daemon, VersionRange::supported(), VersionRange::exactly(3))
        .await
        .expect("protocol 3 connects");
    let refused = app
        .feedback_resolve(ResolveFeedbackRequest {
            id: FeedbackId(1),
            note: "done".into(),
            session_id: None,
            commits: Vec::new(),
        })
        .await
        .expect_err("protocol 3 has no agent resolution");
    assert!(
        refused.to_string().contains("unsupported_request"),
        "{refused}"
    );
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn feedback_requests_need_protocol_two() {
    let daemon = start_daemon(Vec::new()).await;
    // A bridge whose window still reaches protocol 1.
    let window = VersionRange {
        min: 1,
        max: VersionRange::supported().max,
    };
    let (app, _events) = connect(&daemon, window, VersionRange::exactly(1))
        .await
        .expect("protocol 1 connects");
    let refused = app
        .feedback_list(FeedbackQuery::default())
        .await
        .expect_err("protocol 1 has no feedback requests");
    assert!(
        refused.to_string().contains("unsupported_request"),
        "{refused}"
    );
    daemon.stop().await;
}

fn report(
    app: &str,
    session: &str,
) -> bcode_session_bridge::models::bcode_feedback_models::ReportFeedbackRequest {
    use bcode_session_bridge::models::bcode_feedback_models::{
        AgentReport, Reporter, ReporterKind,
    };
    bcode_session_bridge::models::bcode_feedback_models::ReportFeedbackRequest {
        report: AgentReport {
            app: app.into(),
            title: "pane capture tool missing".into(),
            what_happened: "The docs mention test-app.capture but it was not offered.".into(),
            expected: None,
            impact: None,
            evidence: None,
            area: None,
            fingerprint: Some("tool_unavailable:test-app.capture".into()),
        },
        reporter: Reporter {
            session_id: Some(session.into()),
            ..Reporter::new(ReporterKind::Agent)
        },
        delivery_id: None,
        transcript: None,
        reported_at_ms: None,
        imported: false,
        target_origin: None,
        destination_unknown: false,
        session_authority: None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn apps_report_agent_friction_and_see_occurrences_while_older_apps_never_see_merged_items() {
    use bcode_session_bridge::models::bcode_feedback_models::{
        Actor, FeedbackItem, FeedbackStatus, MergeFeedbackRequest, NoteFeedbackRequest,
        ReportState, ReporterKind,
    };
    let _serial = SERIAL.lock().await;
    let daemon = start_daemon(vec![feedback_plugin()]).await;
    let _state = use_daemon_state(&daemon);
    let (app, _events) = bridge(&daemon).await;
    let first = app
        .feedback_report(report("test-app", "s-1"))
        .await
        .expect("report");
    assert_eq!(first.state, ReportState::Filed);
    let again = app
        .feedback_report(report("test-app", "s-2"))
        .await
        .expect("report");
    assert_eq!(
        (again.state, again.item),
        (ReportState::Attached, first.item)
    );
    let item = app.feedback_get(first.item.unwrap()).await.expect("get");
    assert_eq!(item.reporter_kind(), ReporterKind::Agent);
    assert_eq!(item.occurrence_summary.unwrap().count, 2);

    let other = app
        .feedback_record(RecordFeedbackRequest {
            app: "test-app".into(),
            text: "capture is missing".into(),
            facets: Vec::new(),
        })
        .await
        .expect("record")
        .item
        .id;
    bcode_feedback_client::merge(
        &daemon.client,
        &MergeFeedbackRequest {
            survivor: item.id,
            loser: other,
            reasoning: "same missing tool".into(),
        },
    )
    .await
    .expect("merge");
    let merged = app
        .feedback_get(other)
        .await
        .expect("protocol 5 reads merged items");
    assert_eq!(merged.status, FeedbackStatus::Merged);

    // An application that speaks protocol 4 never receives a status it cannot decode.
    let (old, _events) = connect(&daemon, VersionRange::supported(), VersionRange::exactly(4))
        .await
        .expect("protocol 4 connects");
    let refused = old
        .feedback_get(other)
        .await
        .expect_err("merged needs protocol 5");
    assert!(
        refused.to_string().contains("feedback_status_unsupported"),
        "{refused}"
    );
    // A change that was saved is not reported as refused.
    let noted = old
        .feedback_note(NoteFeedbackRequest {
            id: other,
            actor: Actor::User,
            text: "seen again".into(),
            retriage: false,
        })
        .await
        .expect("the note is saved");
    assert_eq!(noted.status, FeedbackStatus::Dismissed);
    assert_eq!(noted.merged_into, None);
    let kinds = |item: &FeedbackItem| {
        let kinds = item.history.iter().map(|event| event.change.kind());
        kinds.collect::<Vec<_>>()
    };
    assert_eq!(kinds(&noted), ["note"], "protocol 4 has no merges");
    let survivor = old.feedback_get(item.id).await.expect("an open item");
    assert_eq!(kinds(&survivor), [""; 0], "nor reports");
    let read = app.feedback_get(other).await.expect("get");
    assert_eq!(read.status, FeedbackStatus::Merged);
    assert!(
        read.history.len() > merged.history.len(),
        "the note is kept"
    );
    let page = old
        .feedback_list(FeedbackQuery {
            statuses: [FeedbackStatus::Merged, FeedbackStatus::Open].into(),
            ..FeedbackQuery::default()
        })
        .await
        .expect("list");
    assert!(
        page.items
            .iter()
            .all(|item| item.status == FeedbackStatus::Open)
    );
    let refused = old
        .feedback_report(report("test-app", "s-3"))
        .await
        .expect_err("reports need protocol 5");
    assert!(
        refused.to_string().contains("unsupported_request"),
        "{refused}"
    );
    daemon.stop().await;
}
