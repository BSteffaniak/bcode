//! Multi-owner shared feedback service tests with two independent Bcode daemons and separate
//! session stores sharing one remote HTTP feedback service.

mod support;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bcode_client::BcodeClient;
use bcode_feedback::FeedbackStore;
use bcode_feedback::http_server::{
    FeedbackHttpOptions, StandaloneAuth, StandaloneMachine, serve_standalone, system_clock_ms,
};
use bcode_feedback::remote::{
    RemoteFeedbackAuth, RemoteFeedbackClient, RemoteFeedbackConfig, write_device_file,
};
use bcode_feedback_models::contract::client as endpoints;
use bcode_feedback_models::{
    AdjudicationStartedRequest, AdjudicationTurnEndedRequest, AgentReport,
    ClaimIntakeSessionRequest, FeedbackId, GetFeedbackRequest, IntakeSession, IntakeTurnEnding,
    LeaseAdjudicationRequest, LeaseTriageRequest, NoticesShownRequest, RecordFeedbackRequest,
    RecordForTriageRequest, ReportFeedbackRequest, ReportState, Reporter, ReporterKind,
    TriageDispatchState, TriageIntent, TriageStartedRequest, TriageTurnEndedRequest,
};
use bcode_session_models::{
    SessionEventKind, SessionHistoryDirection, SessionHistoryQuery, SessionId,
};
use support::{WAIT, private_directory, private_temporary_directory, state_location};

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct SharedService {
    _dir: tempfile::TempDir,
    _state_guard: bcode_config::StateLocationGuard,
    origin: String,
    store: Arc<Mutex<FeedbackStore>>,
    owner_a_device: std::path::PathBuf,
    owner_b_device: std::path::PathBuf,
    machine_device: std::path::PathBuf,
    server: tokio::task::JoinHandle<()>,
}

impl SharedService {
    async fn start() -> Self {
        let dir = private_temporary_directory();
        let state_guard = bcode_config::push_process_state_location(&state_location(dir.path()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let origin = format!("http://{addr}");

        let owner_a_device = dir.path().join("owner-a.json");
        let owner_b_device = dir.path().join("owner-b.json");
        let machine_device = dir.path().join("remote-vm.json");
        let owner_a_pub = write_device_file(&owner_a_device, &origin, "owner-a").expect("owner a");
        let owner_b_pub = write_device_file(&owner_b_device, &origin, "owner-b").expect("owner b");
        let machine_pub =
            write_device_file(&machine_device, &origin, "remote-vm").expect("remote vm");

        let store = Arc::new(Mutex::new(
            FeedbackStore::open_in_state_dir(&dir.path().join("shared-store")).expect("store"),
        ));
        let auth = Arc::new(
            StandaloneAuth::open(
                origin.clone(),
                BTreeMap::from([
                    ("owner-a".to_owned(), owner_a_pub),
                    ("owner-b".to_owned(), owner_b_pub),
                ]),
                None,
                None,
                Arc::new(|| {
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs())
                }),
            )
            .expect("auth"),
        );
        auth.register_machine(
            "remote-vm",
            StandaloneMachine {
                public_key: machine_pub,
                expires_at: None,
            },
        )
        .expect("register machine");

        let server = tokio::spawn({
            let store = Arc::clone(&store);
            async move {
                let _ = serve_standalone(
                    listener,
                    store,
                    FeedbackHttpOptions::default(),
                    auth,
                    system_clock_ms(),
                )
                .await;
            }
        });
        Self {
            _dir: dir,
            _state_guard: state_guard,
            origin,
            store,
            owner_a_device,
            owner_b_device,
            machine_device,
            server,
        }
    }

    fn stop(self) {
        self.server.abort();
    }
}

struct OwnerDaemon {
    dir: tempfile::TempDir,
    client: BcodeClient,
    shutdown: bcode_agent_runtime::CancellationToken,
    server: tokio::task::JoinHandle<()>,
}

impl OwnerDaemon {
    async fn start(origin: &str, device: &Path, machine: &str) -> Self {
        Self::start_in(private_temporary_directory(), origin, device, machine).await
    }

    async fn start_in(dir: tempfile::TempDir, origin: &str, device: &Path, machine: &str) -> Self {
        let ipc_dir = dir.path().join("ipc");
        private_directory(&ipc_dir);
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(ipc_dir.join("bridge.sock"));
        let location = state_location(dir.path());
        let locations = bcode_config::resolve_state_location_set_with_environment(
            &bcode_config::StateConfig::default(),
            &bcode_config::StateLocationSelection {
                root: Some(dir.path().join("state")),
                profile: None,
            },
            &bcode_config::ConfigEnvironmentSnapshot::new(
                BTreeMap::new(),
                dir.path().to_path_buf(),
            ),
        )
        .expect("locations");

        let mut config = bcode_config::BcodeConfig::default();
        config.model.provider_plugin_id = Some("bcode.fake-provider".into());
        config.model.model_id = Some("fake-echo".into());
        config.skills.enabled = false;
        config.model.prompt_cache.mode =
            serde_json::from_value(serde_json::json!("off")).expect("prompt cache mode");
        let feedback_cfg_json = serde_json::json!({
            "machine": machine,
            "remote": {
                "url": origin,
                "device": device.to_string_lossy(),
            }
        });
        config.plugins.config.insert(
            "bcode.feedback".into(),
            serde_json::from_value(feedback_cfg_json.clone()).expect("feedback plugin config"),
        );

        let ids = vec![
            "bcode.fake-provider".to_owned(),
            "bcode.sdk-session-import".to_owned(),
            "bcode.feedback".to_owned(),
        ];
        let selection =
            bcode_config::plugin_selection_with_default_plugin_ids(&config, ids.clone());
        let context = bcode_ipc::ClientRuntimeContext {
            working_directory: Some(dir.path().to_path_buf()),
            effective_config_toml: Some(Box::new(
                bcode_config::encode_effective_config(&config).expect("encode config"),
            )),
            selected_provider_plugin_id: Some("bcode.fake-provider".into()),
            selected_model_id: Some("fake-echo".into()),
            ..bcode_ipc::ClientRuntimeContext::default()
        };
        let client = BcodeClient::for_state_location(endpoint.clone(), &location)
            .with_runtime_context(Some(context));

        let static_plugins = vec![
            bcode_plugin::StaticBundledPlugin::from_definition(
                include_str!("../../../../plugins/sdk-session-import-plugin/bcode-plugin.toml"),
                bcode_sdk_session_import_plugin::plugin_definition,
            ),
            bcode_plugin::StaticBundledPlugin::from_definition(
                include_str!("../../../../plugins/fake-provider-plugin/bcode-plugin.toml"),
                bcode_fake_provider_plugin::plugin_definition,
            ),
            bcode_plugin::StaticBundledPlugin::from_definition(
                include_str!("../../../../plugins/feedback-plugin/bcode-plugin.toml"),
                bcode_feedback_plugin::plugin_definition,
            ),
        ];
        let plugin_configs = BTreeMap::from([(
            "bcode.feedback".to_owned(),
            bcode_plugin::ResolvedPluginConfig::new(feedback_cfg_json.clone(), feedback_cfg_json)
                .with_state_root(dir.path().join("state")),
        )]);
        let plugins = {
            let _guard = bcode_config::push_process_state_location(&location);
            bcode_server::load_embedded_plugins_with_config(
                &selection,
                &static_plugins,
                plugin_configs,
            )
            .expect("plugins")
        };
        let shutdown = bcode_agent_runtime::CancellationToken::new();
        let server = tokio::spawn({
            let shutdown = shutdown.clone();
            async move {
                let result = bcode_server::run_embedded_with_locations_and_shutdown(
                    endpoint,
                    config,
                    plugins,
                    bcode_model_catalog::ModelCatalogResolver::embedded(),
                    ids,
                    shutdown,
                    Some(locations),
                )
                .await;
                if let Err(error) = result {
                    eprintln!("embedded daemon failed: {error}");
                }
            }
        });
        tokio::time::timeout(WAIT, async {
            while client.ping().await.is_err() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("daemon answers");

        // Open and cache this owner daemon's local feedback store under its own state location so
        // both embedded daemons in the same test process have distinct durable session authorities.
        {
            let _guard = bcode_config::push_process_state_location(&location);
            let _: bcode_feedback_models::IntakeSession =
                bcode_feedback_client::call::<endpoints::IntakeSessionEndpoint>(&client, &())
                    .await
                    .expect("init owner local feedback store");
        }

        Self {
            dir,
            client,
            shutdown,
            server,
        }
    }

    async fn stop(self) -> tempfile::TempDir {
        self.shutdown.cancel();
        let _ = tokio::time::timeout(WAIT, self.server).await;
        self.dir
    }
}

async fn presentation_notes(client: &BcodeClient, session_id: SessionId) -> Vec<String> {
    let page = client
        .session_history_page(
            session_id,
            SessionHistoryQuery {
                cursor: None,
                limit: 64,
                direction: SessionHistoryDirection::Backward,
            },
        )
        .await
        .expect("history");
    page.events
        .into_iter()
        .filter_map(|event| match event.kind {
            SessionEventKind::PluginStatusNote { text, .. } => Some(text),
            _ => None,
        })
        .collect()
}

/// Reproduces Astra R9 #1: two owner daemons with separate session stores sharing one remote
/// feedback service. Owner A starts both a triage turn and an adjudication turn in Owner A's
/// local session store; Owner B's worker pass must NOT fail, steal, or terminalize them.
#[tokio::test]
async fn foreign_owner_cannot_fail_steal_or_terminalize_started_triage_and_adjudication() {
    let _serial = SERIAL.lock().await;
    let service = SharedService::start().await;
    let owner_a = OwnerDaemon::start(&service.origin, &service.owner_a_device, "owner-a").await;
    let owner_b = OwnerDaemon::start(&service.origin, &service.owner_b_device, "owner-b").await;

    // 1. Owner A creates an intake session in Owner A's session store ONLY, and Owner B has its
    //    own independent initialized session store.
    let intake_a = owner_a
        .client
        .create_session(Some("Owner A intake".into()))
        .await
        .expect("owner A session")
        .id;
    let _owner_b_session = owner_b
        .client
        .create_session(Some("Owner B unrelated session".into()))
        .await
        .expect("owner B session")
        .id;

    // 2. Owner A records an item for triage, leases it, and marks its turn started.
    let recorded = bcode_feedback_client::dispatch::record_for_triage(
        &owner_a.client,
        &RecordForTriageRequest {
            item: RecordFeedbackRequest {
                app: "bcode".into(),
                text: "Owner A item awaiting triage".into(),
                facets: Vec::new(),
            },
            triage: TriageIntent::Requested { instructions: None },
        },
    )
    .await
    .expect("record for triage");
    let lease: bcode_feedback_models::TriageLease =
        bcode_feedback_client::call::<endpoints::LeaseTriageEndpoint>(
            &owner_a.client,
            &LeaseTriageRequest {
                id: recorded.id,
                holder: "owner-a-holder".into(),
                lease_ms: 60_000,
            },
        )
        .await
        .expect("lease triage")
        .expect("triage lease");
    bcode_feedback_client::call::<endpoints::TriageStartedEndpoint>(
        &owner_a.client,
        &TriageStartedRequest {
            id: recorded.id,
            holder: lease.holder,
            generation: lease.generation,
            session_id: intake_a.to_string(),
            turn_id: "owner-a-triage-turn-1".into(),
            session_authority: None,
        },
    )
    .await
    .expect("triage started");

    // 3. Seed a pending adjudication report in the shared service, then Owner A leases and starts
    //    its adjudication turn in Owner A's session store.
    let _known = bcode_feedback_client::report(
        &owner_a.client,
        &ReportFeedbackRequest {
            report: AgentReport {
                app: "bcode".into(),
                title: "page_list output ordering bug".into(),
                what_happened: "The page_list output is ordered strangely and hard to read.".into(),
                expected: None,
                impact: None,
                evidence: None,
                area: None,
                fingerprint: None,
            },
            reporter: Reporter {
                session_id: Some("s-1".into()),
                ..Reporter::new(ReporterKind::Agent)
            },
            delivery_id: Some("adj-known-1".into()),
            transcript: None,
            reported_at_ms: Some(1_000),
            imported: false,
            target_origin: None,
            destination_unknown: false,
            session_authority: None,
        },
    )
    .await
    .expect("report known");
    let pending = bcode_feedback_client::report(
        &owner_a.client,
        &ReportFeedbackRequest {
            report: AgentReport {
                app: "bcode".into(),
                title: "page_list ordering confusion".into(),
                what_happened: "Results from page_list come back in a strange order.".into(),
                expected: None,
                impact: None,
                evidence: None,
                area: None,
                fingerprint: None,
            },
            reporter: Reporter {
                session_id: Some("s-2".into()),
                ..Reporter::new(ReporterKind::Agent)
            },
            delivery_id: Some("adj-pending-1".into()),
            transcript: None,
            reported_at_ms: Some(2_000),
            imported: false,
            target_origin: None,
            destination_unknown: false,
            session_authority: None,
        },
    )
    .await
    .expect("report pending");
    assert_eq!(pending.state, ReportState::Pending);

    let batch = bcode_feedback_client::call::<endpoints::LeaseAdjudicationEndpoint>(
        &owner_a.client,
        &LeaseAdjudicationRequest {
            holder: "owner-a-holder".into(),
            lease_ms: 60_000,
            limit: 8,
            ignore_retry_delay: true,
        },
    )
    .await
    .expect("lease adjudication")
    .expect("adjudication batch");
    bcode_feedback_client::call::<endpoints::AdjudicationStartedEndpoint>(
        &owner_a.client,
        &AdjudicationStartedRequest {
            key: batch.key.clone(),
            holder: batch.holder.clone(),
            session_id: intake_a.to_string(),
            turn_id: "owner-a-adj-turn-1".into(),
            session_authority: None,
        },
    )
    .await
    .expect("adjudication started");

    // 4. Owner B (separate session store that does NOT have `intake_a`) runs a worker pass with
    //    `check_started = true`. Owner B must NOT fail, requeue, or terminalize Owner A's turns.
    let flush_b = bcode_feedback_client::flush_outbox(&owner_b.client)
        .await
        .expect("owner B flush");
    assert!(
        flush_b.owner_access,
        "owner B must have owner access: {flush_b:?}"
    );
    assert!(
        bcode_feedback_client::worker::run_pass(&owner_b.client, "owner-b-worker", false, true)
            .await
    );

    let after_triage =
        bcode_feedback_client::get(&owner_a.client, &GetFeedbackRequest { id: recorded.id })
            .await
            .expect("get item");
    let dispatch = after_triage.triage_dispatch.expect("triage dispatch");
    assert_eq!(
        dispatch.state,
        TriageDispatchState::Started,
        "Owner B must not fail or requeue Owner A's running triage turn: {dispatch:?}"
    );
    assert_eq!(dispatch.generation, 1);
    assert_eq!(dispatch.turn_id.as_deref(), Some("owner-a-triage-turn-1"));
    assert_eq!(dispatch.last_error, None);

    let after_report = service
        .store
        .lock()
        .unwrap()
        .stored_report(pending.report)
        .expect("stored report");
    assert_eq!(
        after_report.last_error, None,
        "Owner B must not fail Owner A's running adjudication turn: {after_report:?}"
    );
    let stats = service.store.lock().unwrap().stats().expect("stats");
    assert_eq!(
        stats.llm_turns, 0,
        "Owner B must not terminalize Owner A's running adjudication turn"
    );

    // 5. Direct cross-owner turn-end calls from Owner B are also rejected with `forbidden`.
    let foreign_triage_end = bcode_feedback_client::call::<endpoints::TriageTurnEndedEndpoint>(
        &owner_b.client,
        &TriageTurnEndedRequest {
            id: recorded.id,
            generation: 1,
            turn_id: "owner-a-triage-turn-1".into(),
            ending: IntakeTurnEnding::Failed,
            detail: "foreign attempt".into(),
            session_authority: None,
        },
    )
    .await
    .expect_err("foreign triage turn end must be forbidden");
    assert!(
        matches!(
            foreign_triage_end,
            bcode_feedback_client::FeedbackClientError::Service { ref code, .. }
                if code == "forbidden"
        ),
        "{foreign_triage_end:?}"
    );
    let foreign_adj_end = bcode_feedback_client::call::<endpoints::AdjudicationTurnEndedEndpoint>(
        &owner_b.client,
        &AdjudicationTurnEndedRequest {
            key: batch.key.clone(),
            turn_id: "owner-a-adj-turn-1".into(),
            ending: IntakeTurnEnding::Failed,
            tokens: Some(15),
            detail: Some("foreign attempt".into()),
            session_authority: None,
        },
    )
    .await
    .expect_err("foreign adjudication turn end must be forbidden");
    assert!(
        matches!(
            foreign_adj_end,
            bcode_feedback_client::FeedbackClientError::Service { ref code, .. }
                if code == "forbidden"
        ),
        "{foreign_adj_end:?}"
    );

    // 6. Positive reconciliation + retry across Owner A restart on the SAME state directory:
    //    both started turns finish with Error in Owner A's local session DB; restarted Owner A
    //    retains its durable session_authority and reconciles both cleanly for retry.
    let owner_a_dir = owner_a.stop().await;
    let owner_a_sessions = state_location(owner_a_dir.path())
        .sessions_root()
        .to_path_buf();
    let db = bcode_session::db::SessionDb::open_existing_turso_in_root(intake_a, &owner_a_sessions)
        .await
        .expect("open owner A intake db");
    let mut next_seq = db.last_event_sequence().await.expect("tail").unwrap_or(0) + 1;
    for turn_id in ["owner-a-triage-turn-1", "owner-a-adj-turn-1"] {
        db.append_event(&bcode_session_models::SessionEvent {
            schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence: next_seq,
            timestamp_ms: 5_000 + next_seq,
            session_id: intake_a,
            provenance: None,
            kind: SessionEventKind::ModelTurnFinished {
                turn_id: turn_id.into(),
                outcome: bcode_session_models::ModelTurnOutcome::Error,
                message: Some("transient provider failure".into()),
            },
        })
        .await
        .expect("append turn finished");
        next_seq += 1;
    }
    drop(db);

    let owner_a_restarted = OwnerDaemon::start_in(
        owner_a_dir,
        &service.origin,
        &service.owner_a_device,
        "owner-a",
    )
    .await;
    assert!(
        bcode_feedback_client::worker::run_pass(
            &owner_a_restarted.client,
            "owner-a-worker",
            false,
            true,
        )
        .await
    );

    let reconciled_triage = bcode_feedback_client::get(
        &owner_a_restarted.client,
        &GetFeedbackRequest { id: recorded.id },
    )
    .await
    .expect("reconciled item")
    .triage_dispatch
    .expect("reconciled dispatch");
    assert_eq!(reconciled_triage.state, TriageDispatchState::Queued);
    assert_eq!(reconciled_triage.generation, 2);
    assert!(
        reconciled_triage
            .last_error
            .as_deref()
            .is_some_and(|err| err.contains("transient provider failure")),
        "{reconciled_triage:?}"
    );
    let reconciled_report = service
        .store
        .lock()
        .unwrap()
        .stored_report(pending.report)
        .expect("reconciled report");
    assert!(
        reconciled_report
            .last_error
            .as_deref()
            .is_some_and(|err| err.contains("transient provider failure")),
        "{reconciled_report:?}"
    );
    assert_eq!(service.store.lock().unwrap().stats().unwrap().llm_turns, 1);

    let _ = owner_b.stop().await;
    let _ = owner_a_restarted.stop().await;
    service.stop();
}

/// Reproduces Astra R9 #2: report notices must route ONLY to their authoritative source session
/// store — never appended into a colliding session ID on another owner's daemon and never
/// acknowledged when missing from a foreign owner's daemon.
#[tokio::test]
async fn remote_report_notices_route_only_to_authoritative_source_store() {
    let _serial = SERIAL.lock().await;
    let service = SharedService::start().await;
    let owner_a = OwnerDaemon::start(&service.origin, &service.owner_a_device, "owner-a").await;
    let owner_b = OwnerDaemon::start(&service.origin, &service.owner_b_device, "owner-b").await;

    // 1. Owner A files a report from session `session_a` (absent from Owner B's store).
    let session_a = owner_a
        .client
        .create_session(Some("Owner A session".into()))
        .await
        .expect("owner A session")
        .id;
    let receipt_a = bcode_feedback_client::report(
        &owner_a.client,
        &ReportFeedbackRequest {
            report: AgentReport {
                app: "bcode".into(),
                title: "owner A absent-session notice test".into(),
                what_happened: "triggered in owner A session only".into(),
                expected: None,
                impact: None,
                evidence: None,
                area: None,
                fingerprint: Some("tool_error:r9_notice:owner_a_absent".into()),
            },
            reporter: Reporter {
                session_id: Some(session_a.to_string()),
                ..Reporter::new(ReporterKind::Agent)
            },
            delivery_id: Some("r9-notice-a-1".into()),
            transcript: None,
            reported_at_ms: Some(1_000),
            imported: false,
            target_origin: None,
            destination_unknown: false,
            session_authority: None,
        },
    )
    .await
    .expect("report A");
    assert_eq!(receipt_a.state, ReportState::Filed);

    // 2. Owner B creates a real local session `session_b`, then a remote machine files BOTH a
    //    direct report AND an imported report whose `session_id` collides with `session_b`!
    let session_b = owner_b
        .client
        .create_session(Some("Owner B colliding session".into()))
        .await
        .expect("owner B session")
        .id;
    let machine_client = RemoteFeedbackClient::new(RemoteFeedbackConfig {
        url: service.origin.clone(),
        auth: RemoteFeedbackAuth::DeviceFile(service.machine_device.clone()),
        machine: None,
    })
    .expect("machine client");
    let direct_collide = machine_client
        .report_async(&ReportFeedbackRequest {
            report: AgentReport {
                app: "bcode".into(),
                title: "remote VM direct colliding session notice".into(),
                what_happened: "filed from remote-vm with colliding session id".into(),
                expected: None,
                impact: None,
                evidence: None,
                area: None,
                fingerprint: Some("tool_error:r9_notice:direct_collide".into()),
            },
            reporter: Reporter {
                session_id: Some(session_b.to_string()),
                ..Reporter::new(ReporterKind::Agent)
            },
            delivery_id: Some("r9-notice-vm-direct-1".into()),
            transcript: None,
            reported_at_ms: Some(2_000),
            imported: false,
            target_origin: None,
            destination_unknown: false,
            session_authority: None,
        })
        .await
        .expect("direct remote report");
    assert_eq!(direct_collide.state, ReportState::Filed);

    let imported_collide = bcode_feedback_client::report(
        &owner_a.client,
        &ReportFeedbackRequest {
            report: AgentReport {
                app: "bcode".into(),
                title: "imported machine colliding session notice".into(),
                what_happened: "imported from offline remote-vm with colliding session id".into(),
                expected: None,
                impact: None,
                evidence: None,
                area: None,
                fingerprint: Some("tool_error:r9_notice:imported_collide".into()),
            },
            reporter: Reporter {
                session_id: Some(session_b.to_string()),
                machine: Some("offline-vm".into()),
                ..Reporter::new(ReporterKind::Agent)
            },
            delivery_id: Some("r9-notice-vm-imported-1".into()),
            transcript: None,
            reported_at_ms: Some(3_000),
            imported: true,
            target_origin: None,
            destination_unknown: false,
            session_authority: None,
        },
    )
    .await
    .expect("imported report");
    assert_eq!(imported_collide.state, ReportState::Filed);

    // 3. Direct cross-owner NoticesShownEndpoint from Owner B targeting Owner A's or remote-vm's
    //    reports must fail closed with `forbidden`.
    let foreign_ack = bcode_feedback_client::call::<endpoints::NoticesShownEndpoint>(
        &owner_b.client,
        &NoticesShownRequest {
            reports: vec![receipt_a.report],
            session_authority: None,
        },
    )
    .await
    .expect_err("foreign notice ack must be forbidden");
    assert!(
        matches!(
            foreign_ack,
            bcode_feedback_client::FeedbackClientError::Service { ref code, .. }
                if code == "forbidden"
        ),
        "{foreign_ack:?}"
    );

    // 4. Owner B runs `post_notices`:
    //    - Must NOT acknowledge Owner A's absent-session notice.
    //    - Must NOT append remote-vm's direct or imported notices into Owner B's colliding session.
    let posted_by_b = bcode_feedback_client::adjudication::post_notices(&owner_b.client)
        .await
        .expect("owner B post_notices");
    assert_eq!(
        posted_by_b, 0,
        "Owner B must not deliver or acknowledge foreign notices"
    );
    assert!(
        presentation_notes(&owner_b.client, session_b)
            .await
            .is_empty(),
        "Owner B's colliding session must not receive another machine's notice"
    );

    // 5. Owner A runs `post_notices` and receives ONLY Owner A's own notice in `session_a`!
    let posted_by_a = bcode_feedback_client::adjudication::post_notices(&owner_a.client)
        .await
        .expect("owner A post_notices");
    assert_eq!(
        posted_by_a, 1,
        "Owner A must receive its own pending notice after Owner B ran"
    );
    let notes_a = presentation_notes(&owner_a.client, session_a).await;
    assert_eq!(notes_a.len(), 1);
    assert!(notes_a[0].contains("owner A absent-session notice test"));

    // 6. Owner B files its OWN direct report from `session_b`; Owner A ignores it and Owner B
    //    delivers ONLY Owner B's own notice (never remote-vm's colliding notices).
    let receipt_b = bcode_feedback_client::report(
        &owner_b.client,
        &ReportFeedbackRequest {
            report: AgentReport {
                app: "bcode".into(),
                title: "owner B authoritative local notice".into(),
                what_happened: "triggered directly in owner B session".into(),
                expected: None,
                impact: None,
                evidence: None,
                area: None,
                fingerprint: Some("tool_error:r9_notice:owner_b_own".into()),
            },
            reporter: Reporter {
                session_id: Some(session_b.to_string()),
                ..Reporter::new(ReporterKind::Agent)
            },
            delivery_id: Some("r9-notice-b-own-1".into()),
            transcript: None,
            reported_at_ms: Some(4_000),
            imported: false,
            target_origin: None,
            destination_unknown: false,
            session_authority: None,
        },
    )
    .await
    .expect("report B");
    assert_eq!(receipt_b.state, ReportState::Filed);

    assert_eq!(
        bcode_feedback_client::adjudication::post_notices(&owner_a.client)
            .await
            .expect("owner A second post_notices"),
        0,
        "Owner A must not see or acknowledge Owner B's notice"
    );
    assert_eq!(
        bcode_feedback_client::adjudication::post_notices(&owner_b.client)
            .await
            .expect("owner B second post_notices"),
        1,
        "Owner B must deliver ONLY its own authoritative notice"
    );
    let notes_b = presentation_notes(&owner_b.client, session_b).await;
    assert_eq!(notes_b.len(), 1);
    assert!(notes_b[0].contains("owner B authoritative local notice"));

    let _ = FeedbackId(1);

    let _ = owner_b.stop().await;
    let _ = owner_a.stop().await;
    service.stop();
}

/// Verifies that `IntakeSessionEndpoint` and `ClaimIntakeSessionEndpoint` remain local to each
/// owner daemon's store even when both share a remote feedback service, so neither owner
/// overwrites the other's local intake session.
#[tokio::test]
async fn two_owners_keep_independent_local_intake_sessions() {
    let _serial = SERIAL.lock().await;
    let service = SharedService::start().await;
    let owner_a = OwnerDaemon::start(&service.origin, &service.owner_a_device, "owner-a").await;
    let owner_b = OwnerDaemon::start(&service.origin, &service.owner_b_device, "owner-b").await;

    let intake_a = owner_a
        .client
        .create_session(Some("Owner A local intake".into()))
        .await
        .expect("intake A")
        .id
        .to_string();
    let intake_b = owner_b
        .client
        .create_session(Some("Owner B local intake".into()))
        .await
        .expect("intake B")
        .id
        .to_string();

    let claimed_a: IntakeSession =
        bcode_feedback_client::call::<endpoints::ClaimIntakeSessionEndpoint>(
            &owner_a.client,
            &ClaimIntakeSessionRequest {
                session_id: intake_a.clone(),
                expected: None,
            },
        )
        .await
        .expect("claim A");
    assert_eq!(claimed_a.session_id.as_deref(), Some(intake_a.as_str()));

    let claimed_b: IntakeSession =
        bcode_feedback_client::call::<endpoints::ClaimIntakeSessionEndpoint>(
            &owner_b.client,
            &ClaimIntakeSessionRequest {
                session_id: intake_b.clone(),
                expected: None,
            },
        )
        .await
        .expect("claim B");
    assert_eq!(claimed_b.session_id.as_deref(), Some(intake_b.as_str()));

    let read_a: IntakeSession =
        bcode_feedback_client::call::<endpoints::IntakeSessionEndpoint>(&owner_a.client, &())
            .await
            .expect("read A");
    let read_b: IntakeSession =
        bcode_feedback_client::call::<endpoints::IntakeSessionEndpoint>(&owner_b.client, &())
            .await
            .expect("read B");
    assert_eq!(read_a.session_id.as_deref(), Some(intake_a.as_str()));
    assert_eq!(read_b.session_id.as_deref(), Some(intake_b.as_str()));
    assert_eq!(
        service
            .store
            .lock()
            .unwrap()
            .intake_session()
            .expect("shared intake")
            .session_id,
        None,
        "shared remote store intake session must not be overwritten by owner daemons"
    );

    let _ = owner_b.stop().await;
    let _ = owner_a.stop().await;
    service.stop();
}
