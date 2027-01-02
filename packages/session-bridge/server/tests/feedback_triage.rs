//! Durable feedback triage: an application's feedback is triaged even when the intake agent
//! cannot take it at submission, after the application closed and the daemon restarted, and
//! exactly once.
//!
//! This is its own test binary because it points the process-wide state location at each
//! test's directory: the feedback plugin keeps its store there, and its dispatcher reaches the
//! daemon at that location's default endpoint, where these tests serve it. Tests take turns.

mod support;

use std::path::Path;
use std::time::Duration;

use bcode_client::BcodeClient;
use bcode_feedback_models::contract::client as endpoints;
use bcode_feedback_models::{
    FeedbackId, FeedbackItem, GetFeedbackRequest, IntakeSession, LeaseTriageRequest,
    RecordFeedbackRequest, RecordForTriageRequest, TriageDispatchState, TriageIntent, TriageLease,
    TriageState,
};
use bcode_session_bridge::models::{ToolDescriptor, ToolPolicy, VersionRange};
use bcode_session_bridge::{BridgeClient, BridgeEvents, FeedbackSubmission};
use bcode_session_bridge_server::serve;
use bcode_session_models::{
    SessionEventKind, SessionHistoryDirection, SessionHistoryQuery, SessionId,
};
use support::{
    Served, options, private_directory, private_temporary_directory, serve_daemon, state_location,
};

/// How long the daemon's dispatcher gets to triage recovered items.
const RECOVERY: Duration = Duration::from_secs(90);

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A state root this process now resolves as its own, and the endpoint its daemon serves.
struct Root {
    directory: tempfile::TempDir,
    endpoint: bcode_ipc::IpcEndpoint,
    _state: bcode_config::StateLocationGuard,
}

fn root() -> Root {
    for variable in ["BCODE_IPC_ENDPOINT", "BCODE_SOCKET"] {
        assert!(
            std::env::var_os(variable).is_none(),
            "{variable} would point these tests at another daemon; unset it"
        );
    }
    let directory = private_temporary_directory();
    let state = bcode_config::push_process_state_location(&state_location(directory.path()));
    let endpoint = bcode_ipc::default_endpoint();
    let socket = endpoint.as_unix_socket().expect("unix socket endpoint");
    private_directory(socket.parent().expect("socket directory"));
    Root {
        directory,
        endpoint,
        _state: state,
    }
}

impl Root {
    async fn daemon(&self, provider: bool) -> Served {
        serve_daemon(
            self.directory.path(),
            self.endpoint.clone(),
            plugins(),
            provider,
        )
        .await
    }

    fn path(&self) -> &Path {
        self.directory.path()
    }
}

fn plugins() -> Vec<(bcode_plugin::StaticBundledPlugin, &'static str)> {
    vec![
        (
            bcode_plugin::StaticBundledPlugin::from_definition(
                include_str!("../../../../plugins/feedback-plugin/bcode-plugin.toml"),
                bcode_feedback_plugin::plugin_definition,
            ),
            "bcode.feedback",
        ),
        // Its agents may triage feedback without asking.
        (
            bcode_plugin::StaticBundledPlugin::from_definition(
                include_str!("../../../../plugins/default-agents-plugin/bcode-plugin.toml"),
                bcode_default_agents_plugin::plugin_definition,
            ),
            "bcode.default-agents",
        ),
    ]
}

async fn bridge(client: &BcodeClient) -> (BridgeClient, BridgeEvents) {
    let (app_side, bridge_side) = tokio::io::duplex(1024 * 1024);
    let (bridge_read, bridge_write) = tokio::io::split(bridge_side);
    tokio::spawn(serve(
        bridge_read,
        bridge_write,
        client.clone(),
        options(VersionRange::supported()),
    ));
    let (app_read, app_write) = tokio::io::split(app_side);
    BridgeClient::connect(app_read, app_write, "test-app", VersionRange::supported())
        .await
        .expect("bridge")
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

/// Feedback whose text makes the fake model triage item `id` with `title`.
fn triaging(id: u64, title: &str) -> RecordFeedbackRequest {
    RecordFeedbackRequest {
        app: "test-app".into(),
        text: format!(r#"tool-call feedback.triage {{"id":"fb-{id}","title":"{title}"}}"#),
        facets: Vec::new(),
    }
}

async fn item(client: &BcodeClient, id: FeedbackId) -> FeedbackItem {
    bcode_feedback_client::get(client, &GetFeedbackRequest { id })
        .await
        .expect("get")
}

async fn wait_until_triaged(client: &BcodeClient, ids: &[FeedbackId]) -> Vec<FeedbackItem> {
    let deadline = tokio::time::Instant::now() + RECOVERY;
    loop {
        let mut items = Vec::new();
        for id in ids {
            items.push(item(client, *id).await);
        }
        if items
            .iter()
            .all(|item| item.triage_state == TriageState::Triaged)
        {
            return items;
        }
        if tokio::time::Instant::now() >= deadline {
            let summary: Vec<String> = history(client)
                .await
                .iter()
                .map(|kind| format!("{kind:?}").chars().take(220).collect())
                .collect();
            panic!("not triaged in time: {items:#?}\nintake history: {summary:#?}");
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn intake_session(client: &BcodeClient) -> Option<SessionId> {
    let session: IntakeSession =
        bcode_feedback_client::call::<endpoints::IntakeSessionEndpoint>(client, &())
            .await
            .expect("intake session");
    session.session_id.map(|id| id.parse().expect("session id"))
}

/// Every event of the intake session's recent history.
async fn history(client: &BcodeClient) -> Vec<SessionEventKind> {
    let Some(session_id) = intake_session(client).await else {
        return Vec::new();
    };
    client
        .session_history_page(
            session_id,
            SessionHistoryQuery {
                cursor: None,
                limit: bcode_session_models::MAX_SESSION_HISTORY_READ_EVENTS,
                direction: SessionHistoryDirection::Backward,
            },
        )
        .await
        .expect("history")
        .events
        .into_iter()
        .map(|event| event.kind)
        .collect()
}

/// How many times the intake agent called `feedback.triage` for `id`.
fn triage_calls(history: &[SessionEventKind], id: FeedbackId) -> usize {
    let needle = format!(r#""id":"{id}""#);
    history
        .iter()
        .filter(|kind| match kind {
            SessionEventKind::ToolCallRequested {
                tool_name,
                arguments_json,
                ..
            }
            | SessionEventKind::PositionedToolCallRequested {
                tool_name,
                arguments_json,
                ..
            } => tool_name == "feedback.triage" && arguments_json.contains(&needle),
            _ => false,
        })
        .count()
}

/// The intake turns admitted for item `id`.
fn admitted(history: &[SessionEventKind], id: FeedbackId) -> usize {
    let id = id.to_string();
    history
        .iter()
        .filter(|kind| {
            matches!(kind, SessionEventKind::SubmissionAccepted { submission }
                if submission
                    .admission
                    .origin
                    .as_ref()
                    .and_then(|origin| origin.correlation_id.as_deref())
                    == Some(id.as_str()))
        })
        .count()
}

fn state(submission: &FeedbackSubmission) -> TriageDispatchState {
    submission
        .item
        .triage_dispatch
        .as_ref()
        .expect("the triage request is saved with the item")
        .state
}

#[tokio::test(flavor = "multi_thread")]
async fn feedback_given_during_an_intake_outage_is_triaged_once_after_the_app_closes_and_the_daemon_restarts()
 {
    let _serial = SERIAL.lock().await;
    let root = root();

    // The intake agent's model provider is missing: no intake turn can triage anything.
    let outage = root.daemon(false).await;
    let (app, events) = bridge(&outage.client).await;
    app.register_tools("test-app", vec![capture_tool()], Vec::new())
        .await
        .expect("register");
    let instructions = Some("test-app.capture records the last seconds of the pane.".to_owned());
    let first = app
        .feedback_submit(triaging(1, "First"), instructions.clone(), true)
        .await
        .expect("first submit");
    let second = app
        .feedback_submit(triaging(2, "Second"), instructions, true)
        .await
        .expect("second submit");
    let ids = [first.item.id, second.item.id];
    assert_eq!(ids, [FeedbackId(1), FeedbackId(2)]);
    for submission in [&first, &second] {
        assert_eq!(submission.item.triage_state, TriageState::Pending);
        assert!(
            matches!(
                state(submission),
                TriageDispatchState::Queued | TriageDispatchState::Started
            ),
            "{submission:#?}"
        );
    }

    // The application closes, then its daemon stops, while the provider is still out.
    drop(events);
    drop(app);
    for id in ids {
        let item = item(&outage.client, id).await;
        assert_eq!(item.triage_state, TriageState::Pending, "{item:#?}");
    }
    outage.stop().await;

    // A restarted daemon, whose provider is back, triages both without anyone asking.
    let restored = root.daemon(true).await;
    let items = wait_until_triaged(&restored.client, &ids).await;
    assert_eq!(
        items
            .iter()
            .map(|item| item.headline().to_owned())
            .collect::<Vec<_>>(),
        ["First", "Second"]
    );
    for item in &items {
        let dispatch = item.triage_dispatch.as_ref().expect("request");
        assert_eq!(dispatch.state, TriageDispatchState::Completed, "{item:#?}");
    }
    let history = history(&restored.client).await;
    for id in ids {
        assert_eq!(
            triage_calls(&history, id),
            1,
            "{id} is triaged exactly once"
        );
    }
    assert!(root.path().join("state").exists());
    restored.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn skipped_triage_stays_untriaged_until_a_person_asks() {
    let _serial = SERIAL.lock().await;
    let root = root();
    let daemon = root.daemon(true).await;
    let (app, _events) = bridge(&daemon.client).await;
    let recorded = app
        .feedback_record(triaging(1, "Later"))
        .await
        .expect("record");
    assert_eq!(recorded.intake, None);
    assert_eq!(recorded.triage_error, None);
    assert_eq!(state(&recorded), TriageDispatchState::Skipped);

    // Several dispatcher passes go by without delivering it.
    tokio::time::sleep(Duration::from_secs(5)).await;
    let skipped = item(&daemon.client, recorded.item.id).await;
    assert_eq!(skipped.triage_state, TriageState::Pending);
    assert_eq!(
        skipped.triage_dispatch.map(|dispatch| dispatch.state),
        Some(TriageDispatchState::Skipped)
    );
    assert_eq!(
        triage_calls(&history(&daemon.client).await, recorded.item.id),
        0
    );

    // `feedback triage fb-1`: the person asks, and it is delivered.
    bcode_feedback_client::request_triage(&daemon.client, recorded.item.id)
        .await
        .expect("request");
    let delivery = bcode_feedback_client::deliver(
        &daemon.client,
        recorded.item.id,
        &bcode_feedback_client::holder("test"),
        None,
    )
    .await
    .expect("deliver");
    assert!(delivery.failure.is_none(), "{delivery:#?}");
    wait_until_triaged(&daemon.client, &[recorded.item.id]).await;
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delivery_whose_acknowledgement_was_lost_does_not_start_a_second_turn() {
    let _serial = SERIAL.lock().await;
    let root = root();
    let daemon = root.daemon(true).await;
    let client = &daemon.client;
    // The model answers without triaging, so the item stays deliverable.
    let item = bcode_feedback_client::record_for_triage(
        client,
        &RecordForTriageRequest {
            item: RecordFeedbackRequest {
                app: "test-app".into(),
                text: "the pane froze".into(),
                facets: Vec::new(),
            },
            triage: TriageIntent::Requested { instructions: None },
        },
    )
    .await
    .expect("record");

    // A dispatcher delivers it, and its turn is admitted, but the dispatcher never learns:
    // it records nothing and its (short) lease runs out.
    let lease: TriageLease = bcode_feedback_client::call::<endpoints::LeaseTriageEndpoint>(
        client,
        &LeaseTriageRequest {
            id: item.id,
            holder: "lost".into(),
            lease_ms: 1,
        },
    )
    .await
    .expect("lease")
    .expect("queued");
    let session = bcode_feedback_client::ensure_intake_session(client)
        .await
        .expect("session");
    let lost = bcode_feedback_client::submit_generation(client, session, &lease.item, None, 1)
        .await
        .expect("admitted");
    tokio::time::sleep(Duration::from_millis(5)).await;

    // Another dispatcher delivers the same generation again.
    let retried = bcode_feedback_client::deliver(
        client,
        item.id,
        &bcode_feedback_client::holder("test"),
        None,
    )
    .await
    .expect("deliver");
    // The daemon's dispatcher may hold the item and redeliver it first; either way the
    // generation's turn is the one already admitted.
    let mut current = retried.item;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while current
        .triage_dispatch
        .as_ref()
        .is_none_or(|dispatch| dispatch.state != TriageDispatchState::Started)
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "not started: {current:#?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        current = self::item(client, item.id).await;
    }
    let dispatch = current.triage_dispatch.expect("request");
    if let Some(receipt) = retried.intake {
        assert_eq!(
            receipt.turn_id, lost.turn_id,
            "the same turn, not a second one"
        );
    }
    assert_eq!(
        dispatch.turn_id.as_deref(),
        Some(lost.turn_id.0.as_str()),
        "the same turn, not a second one"
    );
    assert_eq!(dispatch.generation, 1);
    let history = history(client).await;
    assert_eq!(
        admitted(&history, item.id),
        1,
        "one intake turn for the generation: {history:#?}"
    );
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_person_edits_answers_and_curates_triaged_feedback_through_the_bridge() {
    use bcode_feedback_models::{
        AnswerFeedbackRequest, AttachFeedbackRequest, DetachFeedbackRequest, EditFeedbackRequest,
        FeedbackChange, NoteFeedbackRequest, Severity, TriageField, UpdateFeedbackRequest,
    };
    let _serial = SERIAL.lock().await;
    let root = root();
    let daemon = root.daemon(true).await;
    let (app, _events) = bridge(&daemon.client).await;
    // Triage asks one question the person must answer.
    let submitted = app
        .feedback_submit(
            RecordFeedbackRequest {
                app: "test-app".into(),
                text: r#"tool-call feedback.triage {"id":"fb-1","title":"Readout stuck","open_questions":["Which pane?"]}"#
                    .into(),
                facets: Vec::new(),
            },
            None,
            false,
        )
        .await
        .expect("submit");
    let id = submitted.item.id;
    let triaged = wait_until_triaged(&daemon.client, &[id]).await.remove(0);
    assert_eq!(triaged.unanswered_questions(), vec!["Which pane?"]);

    // Answering triages it again; the agent's new turn sees the answer and keeps no question.
    let answered = app
        .feedback_answer(AnswerFeedbackRequest {
            id,
            question: None,
            answer: "the left one".into(),
            retriage: None,
        })
        .await
        .expect("answer");
    assert_eq!(answered.triage_state, TriageState::Pending);
    let retriaged = wait_until_triaged(&daemon.client, &[id]).await.remove(0);
    assert!(retriaged.unanswered_questions().is_empty() || retriaged.answers.len() == 1);
    let turns = history(&daemon.client).await;
    assert!(
        turns
            .iter()
            .any(|kind| format!("{kind:?}").contains("changed since you triaged it")),
        "the re-triage turn lists what changed"
    );

    // The person's own fields survive later triage; edits keep the earlier wording.
    let mut update = UpdateFeedbackRequest::new(id);
    update.set.title = Some("Performance readout freezes".into());
    update.set.severity = Some(Severity::High);
    let updated = app.feedback_update(update).await.expect("update");
    assert_eq!(updated.headline(), "Performance readout freezes");
    app.feedback_edit(EditFeedbackRequest {
        id,
        text: r#"tool-call feedback.triage {"id":"fb-1","title":"Agent title"}"#.into(),
        retriage: None,
    })
    .await
    .expect("edit");
    let edited = wait_until_triaged(&daemon.client, &[id]).await.remove(0);
    assert_eq!(edited.headline(), "Performance readout freezes");
    assert_eq!(
        edited.triage.as_ref().unwrap().severity,
        Some(Severity::High)
    );
    assert_eq!(
        edited.overrides.fields(),
        std::collections::BTreeSet::from([TriageField::Title, TriageField::Severity])
    );

    // Notes and attachments as the person; removing one deletes its copy.
    let source = root.path().join("readout.txt");
    std::fs::write(&source, "CPU 0% MEM 58M").unwrap();
    app.feedback_note(NoteFeedbackRequest {
        id,
        actor: bcode_feedback_models::Actor::Agent,
        text: "seen again after resume".into(),
        retriage: false,
    })
    .await
    .expect("note");
    let attached = app
        .feedback_attach(AttachFeedbackRequest {
            id,
            source: source.to_string_lossy().into_owned(),
            name: "readout.txt".into(),
            media_type: "text/plain".into(),
            description: None,
            sensitive: false,
        })
        .await
        .expect("attach");
    let stored = std::path::PathBuf::from(&attached.attachments[0].path);
    let detached = app
        .feedback_detach(DetachFeedbackRequest {
            id,
            ordinal: 1,
            actor: bcode_feedback_models::Actor::Agent,
        })
        .await
        .expect("detach");
    assert_eq!(detached.attachments.len(), 0);
    assert!(!stored.exists());
    let history = item(&daemon.client, id).await.history;
    let mine: Vec<&str> = history
        .iter()
        .filter(|event| event.by == bcode_feedback_models::Actor::User)
        .map(|event| event.change.kind())
        .collect();
    for kind in [
        "answered",
        "fields_set",
        "edited",
        "note",
        "attached",
        "detached",
    ] {
        assert!(mine.contains(&kind), "{kind} by the person: {mine:?}");
    }
    assert!(history.iter().any(|event| matches!(
        &event.change,
        FeedbackChange::Edited { previous, .. } if previous.contains("Readout stuck")
    )));

    // Asking for triage again on a triaged item starts a new turn.
    let again = app.feedback_triage(id).await.expect("triage");
    assert_eq!(again.triage_state, TriageState::Pending);
    wait_until_triaged(&daemon.client, &[id]).await;
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_intake_session_this_bcode_cannot_write_is_replaced_and_the_item_still_triaged() {
    let _serial = SERIAL.lock().await;
    let root = root();
    let daemon = root.daemon(true).await;
    let first = bcode_feedback_client::record_for_triage(
        &daemon.client,
        &RecordForTriageRequest {
            item: triaging(1, "First"),
            triage: TriageIntent::Requested { instructions: None },
        },
    )
    .await
    .expect("record");
    wait_until_triaged(&daemon.client, &[first.id]).await;
    let stale = intake_session(&daemon.client)
        .await
        .expect("intake session");
    daemon.stop().await;

    // A newer Bcode used a storage feature in the intake session that this build cannot write.
    let sessions = state_location(root.path()).sessions_root().to_path_buf();
    let db = bcode_session::db::SessionDb::open_existing_turso_in_root(stale, &sessions)
        .await
        .expect("intake session database");
    db.database()
        .insert("session_storage_features")
        .value("feature_id", "newer.intake_feature")
        .value("class", "write_incompat")
        .value("recorded_at_ms", 0_i64)
        .execute(db.database())
        .await
        .expect("record a newer feature");
    drop(db);

    let restored = root.daemon(true).await;
    let second = bcode_feedback_client::record_for_triage(
        &restored.client,
        &RecordForTriageRequest {
            item: triaging(2, "Second"),
            triage: TriageIntent::Requested { instructions: None },
        },
    )
    .await
    .expect("record");
    wait_until_triaged(&restored.client, &[second.id]).await;
    let fresh = intake_session(&restored.client)
        .await
        .expect("intake session");
    assert_ne!(fresh, stale, "the unwritable intake session was replaced");
    restored.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn started_turn_checks_are_non_owning_and_do_not_steal_intake_leases() {
    let _serial = SERIAL.lock().await;
    let root = root();
    let daemon = root.daemon(false).await;
    let sessions_root = state_location(root.path()).sessions_root().to_path_buf();

    // Create and record a started triage pointing at an idle intake session whose turn has not
    // finished yet.
    let intake = bcode_feedback_client::ensure_intake_session(&daemon.client)
        .await
        .expect("intake session");
    let recorded = bcode_feedback_client::record_for_triage(
        &daemon.client,
        &RecordForTriageRequest {
            item: RecordFeedbackRequest {
                app: "bcode".into(),
                text: "non-owning dispatcher check".into(),
                facets: Vec::new(),
            },
            triage: TriageIntent::Requested { instructions: None },
        },
    )
    .await
    .expect("record");
    let lease: TriageLease = bcode_feedback_client::call::<endpoints::LeaseTriageEndpoint>(
        &daemon.client,
        &LeaseTriageRequest {
            id: recorded.id,
            holder: "test".into(),
            lease_ms: 60_000,
        },
    )
    .await
    .expect("lease")
    .expect("item leased");
    let _: FeedbackItem = bcode_feedback_client::call::<endpoints::TriageStartedEndpoint>(
        &daemon.client,
        &bcode_feedback_models::TriageStartedRequest {
            id: recorded.id,
            holder: lease.holder.clone(),
            generation: lease.generation,
            session_id: intake.to_string(),
            turn_id: "turn-in-progress".into(),
            session_authority: None,
        },
    )
    .await
    .expect("mark started");

    // Ensure the intake session starts with no live lease.
    let _ = daemon.client.release_session_ownership(intake).await;
    assert!(
        bcode_session::lease::active_session_owners(&sessions_root, intake)
            .expect("owners")
            .is_empty(),
        "intake session should start unleased"
    );

    // Running a dispatcher pass with check_started = true must observe history and queue status
    // without acquiring a session lease or attaching a client.
    assert!(
        bcode_feedback_client::worker::run_pass(&daemon.client, "dispatcher-check", false, true)
            .await
    );
    assert!(
        bcode_session::lease::active_session_owners(&sessions_root, intake)
            .expect("owners")
            .is_empty(),
        "started-turn and queue-status checks must not acquire a session lease"
    );

    // Hold a foreign daemon lease (simulating another Bcode build owning the intake session).
    let foreign_context = bcode_session::lease::SessionLeaseOwnerContext {
        daemon_instance_id: Some("foreign-build-daemon".into()),
        build_fingerprint: Some("foreign-build-v69".into()),
        ..bcode_session::lease::SessionLeaseOwnerContext::default()
    };
    let foreign_lease =
        bcode_session::lease::acquire_session_lease(&sessions_root, intake, &foreign_context)
            .expect("foreign lease");
    assert!(
        bcode_feedback_client::worker::run_pass(&daemon.client, "dispatcher-check", false, true)
            .await
    );
    let owners =
        bcode_session::lease::active_session_owners(&sessions_root, intake).expect("owners");
    assert_eq!(owners.len(), 1);
    assert_eq!(
        owners[0].daemon_instance_id.as_deref(),
        Some("foreign-build-daemon"),
        "foreign daemon lease must remain undisturbed"
    );
    drop(foreign_lease);

    // Once the started turn finishes durably, a non-owning pass observes ModelTurnFinished and
    // reconciles the started triage without acquiring a lease.
    let db = bcode_session::db::SessionDb::open_existing_turso_in_root(intake, &sessions_root)
        .await
        .expect("open intake db");
    let next_seq = db.last_event_sequence().await.expect("tail").unwrap_or(0) + 1;
    db.append_event(&bcode_session_models::SessionEvent {
        schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
        sequence: next_seq,
        timestamp_ms: 100,
        session_id: intake,
        provenance: None,
        kind: SessionEventKind::ModelTurnFinished {
            turn_id: "turn-in-progress".into(),
            outcome: bcode_session_models::ModelTurnOutcome::Error,
            message: Some("provider failure".into()),
        },
    })
    .await
    .expect("append terminal turn outcome");
    drop(db);

    assert!(
        bcode_feedback_client::worker::run_pass(&daemon.client, "dispatcher-check", false, true)
            .await
    );
    assert!(
        bcode_session::lease::active_session_owners(&sessions_root, intake)
            .expect("owners")
            .is_empty(),
        "reconciling an ended turn must remain non-owning"
    );
    let updated = item(&daemon.client, recorded.id).await;
    assert_ne!(
        updated
            .triage_dispatch
            .as_ref()
            .map(|dispatch| dispatch.state),
        Some(TriageDispatchState::Started),
        "ended turn must be reconciled out of Started state: {:?}",
        updated.triage_dispatch
    );

    daemon.stop().await;
}

/// Input for the intake session about `work`, submitted under `key`, whose submitting client's
/// context is gone.
fn held_submission(work: &str, key: String, turn: &str) -> bcode_session_models::PromptSubmission {
    bcode_session_models::PromptSubmission {
        id: bcode_session_models::SubmissionId(format!("submission-{turn}")),
        client_id: bcode_session_models::ClientId::new(),
        text: "decide".into(),
        admission: bcode_session_models::TurnAdmissionMetadata {
            origin: Some(bcode_session_models::TurnOrigin {
                producer: bcode_feedback_models::FEEDBACK_INTAKE_APP_ID.into(),
                correlation_id: Some(work.into()),
                display_label: None,
            }),
            idempotency_key: Some(key),
            ..bcode_session_models::TurnAdmissionMetadata::default()
        },
        requested_placement: bcode_session_models::SubmissionPlacement::FollowUp,
        target: bcode_session_models::SubmissionTarget::OwnTurn {
            turn_id: bcode_session_models::TurnId(turn.into()),
        },
        execution_descriptor: None,
        redirected_from: None,
        steering_refusal: None,
        work: None,
    }
}

/// Report `what` about `page_list`'s output from `session`, as an agent.
fn report(
    store: &bcode_feedback::FeedbackStore,
    session: &str,
    what: &str,
) -> bcode_feedback_models::ReportReceipt {
    store
        .report(
            &bcode_feedback_models::ReportFeedbackRequest {
                report: bcode_feedback_models::AgentReport {
                    app: "bcode".into(),
                    title: "page_list output is confusing".into(),
                    what_happened: what.into(),
                    expected: None,
                    impact: None,
                    evidence: None,
                    area: None,
                    fingerprint: Some("confusing_output:page_list".into()),
                },
                reporter: bcode_feedback_models::Reporter {
                    session_id: Some(session.into()),
                    ..bcode_feedback_models::Reporter::new(
                        bcode_feedback_models::ReporterKind::Agent,
                    )
                },
                delivery_id: None,
                transcript: None,
                reported_at_ms: None,
                imported: false,
                target_origin: None,
                destination_unknown: false,
                session_authority: None,
            },
            &bcode_feedback_models::ReportPolicy::default(),
            1_000,
        )
        .expect("report")
}

/// A batch's turn that is held, as a stopped daemon can leave it, behind held turns nothing
/// waits for any more: of an item triaged meanwhile, of an item with a newer request, and of a
/// batch without reports. The next daemon releases them all and has the report decided.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_turn_for_a_batch_of_reports_is_released_and_the_reports_are_decided() {
    let _serial = SERIAL.lock().await;
    let root = root();
    let sessions_root = state_location(root.path()).sessions_root().to_path_buf();
    let sessions =
        bcode_session::SessionManager::persistent(&sessions_root).expect("session store");
    let intake = sessions
        .create_session(None, root.path().to_owned())
        .await
        .expect("intake session")
        .id;

    let store_root = bcode_config::default_state_dir();
    let (triaged, asked_again, pending) = tokio::task::spawn_blocking(move || {
        let store = bcode_feedback::FeedbackStore::open_in_state_dir(&store_root).expect("store");
        let triaged = store
            .record(&triaging(1, "Triaged"), 1_000)
            .expect("record")
            .id;
        store.request_triage(triaged, 1_000).expect("request");
        store
            .triage(
                &bcode_feedback_models::TriageFeedbackRequest {
                    id: triaged,
                    triage: bcode_feedback_models::Triage {
                        title: "Triaged by hand".into(),
                        ..bcode_feedback_models::Triage::default()
                    },
                },
                1_000,
            )
            .expect("triage");
        let asked_again = store
            .record(&triaging(2, "Asked again"), 1_000)
            .expect("record")
            .id;
        store.request_triage(asked_again, 1_000).expect("request");
        store
            .triage(
                &bcode_feedback_models::TriageFeedbackRequest {
                    id: asked_again,
                    triage: bcode_feedback_models::Triage {
                        title: "Triaged by hand".into(),
                        ..bcode_feedback_models::Triage::default()
                    },
                },
                1_000,
            )
            .expect("triage");
        let newer = store
            .request_triage(asked_again, 1_000)
            .expect("request again")
            .triage_dispatch
            .expect("request");
        assert_eq!(
            (newer.state, newer.generation),
            (TriageDispatchState::Queued, 2)
        );
        let known = report(
            &store,
            "s-1",
            "The page_list output is ordered strangely and hard to read.",
        )
        .item
        .expect("filed");
        // The fake model runs the last line when it gets to see the report.
        let pending = report(
            &store,
            "s-2",
            &format!(
                "Results from page_list come back in a strange order.\n\
                 tool-call feedback.adjudicate {{\"report\":\"r-2\",\"decision\":\"attach\",\
                 \"item\":\"{known}\",\"reasoning\":\"The same order.\"}}"
            ),
        );
        assert_eq!(
            pending.state,
            bcode_feedback_models::ReportState::Pending,
            "{pending:?}"
        );
        assert_eq!(pending.report.to_string(), "r-2");
        let batch = store
            .lease_adjudication(
                &bcode_feedback_models::LeaseAdjudicationRequest {
                    holder: "stopped".into(),
                    lease_ms: 1,
                    limit: 8,
                    ignore_retry_delay: true,
                },
                1_000,
            )
            .expect("lease")
            .expect("batch");
        store
            .adjudication_started(&bcode_feedback_models::AdjudicationStartedRequest {
                key: batch.key,
                holder: batch.holder,
                session_id: intake.to_string(),
                turn_id: "held-batch".into(),
                session_authority: None,
            })
            .expect("started");
        store
            .claim_intake_session(&bcode_feedback_models::ClaimIntakeSessionRequest {
                session_id: intake.to_string(),
                expected: None,
            })
            .expect("claim");
        (triaged, asked_again, pending.report)
    })
    .await
    .expect("prepare the store");
    let batch = |key: &str| format!("feedback-reports:{key}:1");
    for (work, key, turn) in [
        (
            triaged.to_string(),
            bcode_feedback_models::triage_idempotency_key(triaged, 1),
            "held-item",
        ),
        (
            asked_again.to_string(),
            bcode_feedback_models::triage_idempotency_key(asked_again, 1),
            "held-older",
        ),
        ("r-99".to_owned(), batch("r-99"), "held-orphan"),
        (
            pending.to_string(),
            batch(&pending.to_string()),
            "held-batch",
        ),
    ] {
        sessions
            .accept_submission(intake, held_submission(&work, key, turn))
            .await
            .expect("accept");
    }
    sessions
        .release_idle_session_resources(intake)
        .await
        .expect("release");
    drop(sessions);

    let daemon = root.daemon(true).await;
    let deadline = tokio::time::Instant::now() + RECOVERY;
    let decided = loop {
        let reports = bcode_feedback_client::reports(
            &daemon.client,
            &bcode_feedback_models::ReportQuery {
                id: Some(pending),
                ..bcode_feedback_models::ReportQuery::default()
            },
        )
        .await
        .expect("reports");
        let [report] = reports.as_slice() else {
            panic!("one report: {reports:?}");
        };
        if report.decided_by.is_some() {
            break report.clone();
        }
        if tokio::time::Instant::now() > deadline {
            panic!(
                "not decided: {report:#?}\n{:#?}",
                history(&daemon.client).await
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert_eq!(
        (decided.state, decided.decided_by),
        (
            bcode_feedback_models::ReportState::Attached,
            Some(bcode_feedback_models::DecidedBy::Llm)
        ),
        "{decided:#?}"
    );
    let released = history(&daemon.client)
        .await
        .into_iter()
        .filter(|kind| matches!(kind, SessionEventKind::SubmissionPendingCancelled { .. }))
        .count();
    assert_eq!(released, 4, "all held turns are released, once");
    daemon.stop().await;
}
