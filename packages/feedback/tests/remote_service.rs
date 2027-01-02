//! End-to-end tests for the shared remote feedback HTTP server and client.
#![cfg(all(feature = "http-server", feature = "http-client"))]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use bcode_feedback::FeedbackStore;
use bcode_feedback::http_server::{
    FeedbackHttpOptions, StandaloneAuth, StandaloneMachine, standalone_router, system_clock_ms,
};
use bcode_feedback::remote::{
    RemoteFeedbackAuth, RemoteFeedbackClient, RemoteFeedbackConfig, RemoteFeedbackError,
    register_machine, remove_machine, write_device_file,
};
use bcode_feedback_models::{
    Actor, AgentReport, Facet, FeedbackQuery, FeedbackStatus, GetTranscriptRequest,
    OccurrenceTranscript, RecordFeedbackRequest, ReportFeedbackRequest, ReportPolicy, ReportState,
    Reporter, ReporterKind, ResolveFeedbackRequest, SetFeedbackStatusRequest,
};

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

async fn start_server(
    store_dir: &std::path::Path,
    options: FeedbackHttpOptions,
    owner_key: String,
) -> (String, Arc<StandaloneAuth>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let origin = format!("http://{addr}");
    let store = Arc::new(Mutex::new(
        FeedbackStore::open_in_state_dir(store_dir).unwrap(),
    ));
    let auth = Arc::new(
        StandaloneAuth::open(
            origin.clone(),
            BTreeMap::from([("owner".to_owned(), owner_key)]),
            None,
            Some(store_dir.join("machines.json")),
            Arc::new(now_secs),
        )
        .unwrap(),
    );
    let app = standalone_router(store, options, Arc::clone(&auth), system_clock_ms());
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (origin, auth, handle)
}

fn sample_report(session: &str, transcript: &str, delivery_id: &str) -> ReportFeedbackRequest {
    ReportFeedbackRequest {
        report: AgentReport {
            app: "bcode".into(),
            title: "page_create missing".into(),
            what_happened: "Instructions mention page_create but it was not offered".into(),
            expected: Some("page_create is in tool list".into()),
            impact: None,
            evidence: Some("unknown tool: page_create".into()),
            area: Some("tools".into()),
            fingerprint: Some("tool_unavailable:page_create".into()),
        },
        reporter: Reporter {
            kind: ReporterKind::Agent,
            session_id: Some(session.into()),
            model: Some("fake/model".into()),
            profile: Some("build".into()),
            app_version: Some("0.9.0".into()),
            // Intentionally wrong/spoofed machine name to verify server stamps the real one.
            machine: Some("spoofed-machine".into()),
            collected_by: None,
            repository: Some("BSteffaniak/bcode".into()),
        },
        delivery_id: Some(delivery_id.into()),
        transcript: Some(OccurrenceTranscript::new(transcript.into(), false, Some(4))),
        reported_at_ms: None,
        imported: false,
        target_origin: None,
        destination_unknown: false,
        session_authority: None,
    }
}

#[tokio::test]
async fn two_machines_deduplicate_least_privilege_and_revocation_keeps_transcripts() {
    let dir = tempfile::tempdir().unwrap();
    let owner_file = dir.path().join("owner.json");
    let vm_a_file = dir.path().join("vm-a.json");
    let vm_b_file = dir.path().join("vm-b.json");

    // Pre-generate owner key against placeholder origin, then rewrite after port bind.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let origin = format!("http://{addr}");
    drop(listener);

    let owner_pub = write_device_file(&owner_file, &origin, "owner").unwrap();
    let vm_a_pub = write_device_file(&vm_a_file, &origin, "vm-a").unwrap();
    let vm_b_pub = write_device_file(&vm_b_file, &origin, "vm-b").unwrap();

    // Rebind on a fresh port and write device files for the actual origin.
    let (origin, _auth, server) =
        start_server(dir.path(), FeedbackHttpOptions::default(), owner_pub).await;

    let owner_client = RemoteFeedbackClient::new(RemoteFeedbackConfig {
        url: origin.clone(),
        auth: RemoteFeedbackAuth::DeviceFile(owner_file),
        machine: Some("laptop".into()),
    })
    .unwrap();
    let vm_a = RemoteFeedbackClient::new(RemoteFeedbackConfig {
        url: origin.clone(),
        auth: RemoteFeedbackAuth::DeviceFile(vm_a_file),
        machine: None,
    })
    .unwrap();
    let vm_b = RemoteFeedbackClient::new(RemoteFeedbackConfig {
        url: origin.clone(),
        auth: RemoteFeedbackAuth::DeviceFile(vm_b_file),
        machine: None,
    })
    .unwrap();

    // Owner registers vm-a and vm-b.
    register_machine(&owner_client, "vm-a", &vm_a_pub, None)
        .await
        .unwrap();
    register_machine(&owner_client, "vm-b", &vm_b_pub, None)
        .await
        .unwrap();

    // Two machines report the same problem -> one item with two occurrences, server stamps machine.
    let r1 = vm_a
        .report_async(&sample_report("sess-a", "transcript from vm-a", "del-1"))
        .await
        .unwrap();
    assert_eq!(r1.state, ReportState::Filed);
    assert!(!r1.replayed);
    let item_id = r1.item.expect("item filed");

    // Replaying the same delivery_id over HTTP returns the original Filed receipt with
    // `replayed = true` and leaves occurrence counts unchanged.
    let r1_replay = vm_a
        .report_async(&sample_report("sess-a", "transcript from vm-a", "del-1"))
        .await
        .unwrap();
    assert_eq!(r1_replay.report, r1.report);
    assert_eq!(r1_replay.state, ReportState::Filed);
    assert!(r1_replay.replayed);
    assert_eq!(r1_replay.item, Some(item_id));

    let r2 = vm_b
        .report_async(&sample_report("sess-b", "transcript from vm-b", "del-1"))
        .await
        .unwrap();
    assert_eq!(r2.state, ReportState::Attached);
    assert_eq!(r2.item, Some(item_id));

    // Owner reads item: 2 occurrences with real machine provenance (not spoofed).
    let item = tokio::task::spawn_blocking({
        let owner_client = RemoteFeedbackClient::new(RemoteFeedbackConfig {
            url: origin.clone(),
            auth: RemoteFeedbackAuth::DeviceFile(dir.path().join("owner.json")),
            machine: None,
        })
        .unwrap();
        move || owner_client.get(item_id)
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(item.occurrences.len(), 2);
    assert_eq!(
        item.occurrences[0].reporter.machine.as_deref(),
        Some("vm-b")
    );
    assert_eq!(
        item.occurrences[0].reporter.session_id.as_deref(),
        Some("sess-b")
    );
    assert_eq!(
        item.occurrences[0].reporter.repository.as_deref(),
        Some("BSteffaniak/bcode")
    );
    assert_eq!(
        item.occurrences[0].reporter.app_version.as_deref(),
        Some("0.9.0")
    );
    assert!(item.occurrences[0].has_transcript);
    assert_eq!(
        item.occurrences[1].reporter.machine.as_deref(),
        Some("vm-a")
    );
    assert_eq!(
        item.occurrences[1].reporter.session_id.as_deref(),
        Some("sess-a")
    );
    assert!(item.occurrences[1].has_transcript);

    let occ_a_id = item.occurrences[1].id;
    let occ_b_id = item.occurrences[0].id;

    // Machine A can search what others have reported (and sensitive facets stay redacted).
    let secret_item = tokio::task::spawn_blocking({
        let owner_client = RemoteFeedbackClient::new(RemoteFeedbackConfig {
            url: origin.clone(),
            auth: RemoteFeedbackAuth::DeviceFile(dir.path().join("owner.json")),
            machine: None,
        })
        .unwrap();
        move || {
            owner_client.record(&RecordFeedbackRequest {
                app: "bcode".into(),
                text: "secret item".into(),
                facets: vec![Facet {
                    key: "token".into(),
                    value: "super-secret".into(),
                    sensitive: true,
                }],
            })
        }
    })
    .await
    .unwrap()
    .unwrap();

    let vm_a_search = tokio::task::spawn_blocking({
        let origin = origin.clone();
        let vm_a_path = dir.path().join("vm-a.json");
        move || {
            let client = RemoteFeedbackClient::new(RemoteFeedbackConfig {
                url: origin,
                auth: RemoteFeedbackAuth::DeviceFile(vm_a_path),
                machine: None,
            })
            .unwrap();
            let page = client.list(&FeedbackQuery::default()).unwrap();
            let secret = client.get(secret_item.id).unwrap();
            let transcript_err = client
                .get_transcript(&GetTranscriptRequest {
                    item: item_id,
                    occurrence: occ_b_id,
                })
                .unwrap_err();
            let resolve_err = client
                .resolve(&ResolveFeedbackRequest {
                    id: item_id,
                    note: "tried to resolve".into(),
                    session_id: None,
                    commits: Vec::new(),
                })
                .unwrap_err();
            let status_err = client
                .set_status(&SetFeedbackStatusRequest {
                    id: item_id,
                    status: FeedbackStatus::Verified,
                    actor: Actor::User,
                    note: None,
                    session_id: None,
                    commits: Vec::new(),
                })
                .unwrap_err();
            (page, secret, transcript_err, resolve_err, status_err)
        }
    })
    .await
    .unwrap();

    assert_eq!(vm_a_search.0.items.len(), 2);
    assert_eq!(
        vm_a_search.1.facets[0].value,
        bcode_feedback_models::REDACTED_VALUE
    );
    assert_eq!(vm_a_search.2.code(), "forbidden");
    assert_eq!(vm_a_search.3.code(), "forbidden");
    assert_eq!(vm_a_search.4.code(), "forbidden");

    // Delete/revoke vm-b: its credential stops working immediately, yet owner can still read its
    // reports and transcript!
    remove_machine(&owner_client, "vm-b").await.unwrap();
    let revoked_err = vm_b
        .report_async(&sample_report("sess-b2", "after deletion", "del-2"))
        .await
        .unwrap_err();
    assert!(
        matches!(revoked_err, RemoteFeedbackError::Service { ref code, .. } if code == "unauthorized"),
        "expected unauthorized after revocation, got {revoked_err:?}"
    );

    let (t_a, t_b, resolved) = tokio::task::spawn_blocking({
        let origin = origin.clone();
        let owner_path = dir.path().join("owner.json");
        move || {
            let client = RemoteFeedbackClient::new(RemoteFeedbackConfig {
                url: origin,
                auth: RemoteFeedbackAuth::DeviceFile(owner_path),
                machine: None,
            })
            .unwrap();
            let t_a = client
                .get_transcript(&GetTranscriptRequest {
                    item: item_id,
                    occurrence: occ_a_id,
                })
                .unwrap();
            let t_b = client
                .get_transcript(&GetTranscriptRequest {
                    item: item_id,
                    occurrence: occ_b_id,
                })
                .unwrap();
            let resolved = client
                .resolve(&ResolveFeedbackRequest {
                    id: item_id,
                    note: "fixed by owner".into(),
                    session_id: None,
                    commits: vec!["abc123".into()],
                })
                .unwrap();
            (t_a, t_b, resolved)
        }
    })
    .await
    .unwrap();
    assert_eq!(t_a.text, "transcript from vm-a");
    assert_eq!(t_b.text, "transcript from vm-b");
    assert_eq!(resolved.status, FeedbackStatus::AgentResolved);

    // Capabilities check: owner can manage, machine cannot.
    assert!(owner_client.has_owner_access_async().await);
    assert!(!vm_a.has_owner_access_async().await);

    // Silence unused variable warning for `vm_a`.
    drop(vm_a);
    server.abort();
}

#[tokio::test]
async fn offline_machine_queues_locally_and_flushes_once_without_duplicates() {
    let dir = tempfile::tempdir().unwrap();
    let local_store = FeedbackStore::open_in_state_dir(&dir.path().join("machine-state")).unwrap();

    // Machine is offline: bind a port and drop it so connection is refused.
    let dead_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_addr = dead_listener.local_addr().unwrap();
    drop(dead_listener);
    let offline_client = RemoteFeedbackClient::new(RemoteFeedbackConfig {
        url: format!("http://{dead_addr}"),
        auth: RemoteFeedbackAuth::BearerToken("unused".into()),
        machine: Some("vm-offline".into()),
    })
    .unwrap();

    let mut report = sample_report("sess-off", "offline transcript", "off-delivery-1");
    report.reporter.machine = Some("vm-offline".into());
    let err = offline_client.report_async(&report).await.unwrap_err();
    assert!(err.is_offline(), "expected offline error, got {err:?}");

    // Now the remote server comes online.
    let server_dir = dir.path().join("server-state");
    let owner_file = dir.path().join("owner.json");
    let machine_file = dir.path().join("vm-offline.json");
    let owner_pub = write_device_file(&owner_file, "https://placeholder.example", "owner").unwrap();
    let machine_pub =
        write_device_file(&machine_file, "https://placeholder.example", "vm-offline").unwrap();
    let (origin, auth, server) = start_server(
        &server_dir,
        FeedbackHttpOptions {
            policy: ReportPolicy::default(),
            agent_resolution_disabled: false,
        },
        owner_pub,
    )
    .await;
    auth.register_machine(
        "vm-offline",
        StandaloneMachine {
            public_key: machine_pub,
            expires_at: None,
        },
    )
    .unwrap();

    // Queue locally in the machine's outbox bound to `origin`.
    local_store
        .enqueue_outbox_for_target(&report, Some(&origin), 1_000)
        .unwrap();
    assert_eq!(local_store.outbox_count().unwrap(), 1);

    let online_machine = RemoteFeedbackClient::new(RemoteFeedbackConfig {
        url: origin.clone(),
        auth: RemoteFeedbackAuth::DeviceFile(machine_file),
        machine: None,
    })
    .unwrap();

    // Flush outbox -> delivered once, and machine client reports owner_access = false.
    let first_flush = online_machine
        .flush_outbox_async(&local_store)
        .await
        .unwrap();
    assert_eq!(
        (
            first_flush.sent,
            first_flush.pending,
            first_flush.failed,
            first_flush.quarantined,
            first_flush.owner_access
        ),
        (1, 0, 0, 0, false)
    );

    // Re-enqueuing & re-flushing the same delivery_id (simulating lost ACK) creates NO duplicate.
    local_store
        .enqueue_outbox_for_target(&report, Some(&origin), 2_000)
        .unwrap();
    let second_flush = online_machine
        .flush_outbox_async(&local_store)
        .await
        .unwrap();
    assert_eq!(
        (second_flush.sent, second_flush.pending, second_flush.failed),
        (1, 0, 0)
    );

    // Verify server has exactly 1 report and 1 occurrence with repeat_count = 1.
    let stats = tokio::task::spawn_blocking(move || {
        let owner = RemoteFeedbackClient::new(RemoteFeedbackConfig {
            url: origin,
            auth: RemoteFeedbackAuth::DeviceFile(owner_file),
            machine: None,
        })
        .unwrap();
        let stats = owner.stats().unwrap();
        let page = owner.list(&FeedbackQuery::default()).unwrap();
        let item = owner.get(page.items[0].id).unwrap();
        (stats, item)
    })
    .await
    .unwrap();
    assert_eq!(stats.0.reports, 1);
    assert_eq!(stats.1.occurrences.len(), 1);
    assert_eq!(stats.1.occurrences[0].repeat_count, 1);
    assert_eq!(
        stats.1.occurrences[0].reporter.machine.as_deref(),
        Some("vm-offline")
    );

    server.abort();
}

#[tokio::test]
async fn switching_remote_services_does_not_disclose_queued_transcripts() {
    let dir = tempfile::tempdir().unwrap();
    let local_store = FeedbackStore::open_in_state_dir(&dir.path().join("local")).unwrap();

    let owner_a_file = dir.path().join("owner-a.json");
    let owner_b_file = dir.path().join("owner-b.json");
    let vm_file = dir.path().join("vm.json");
    let owner_a_pub = write_device_file(&owner_a_file, "https://a.example", "owner").unwrap();
    let owner_b_pub = write_device_file(&owner_b_file, "https://b.example", "owner").unwrap();
    let vm_pub = write_device_file(&vm_file, "https://a.example", "vm-1").unwrap();

    let (origin_a, auth_a, server_a) = start_server(
        &dir.path().join("server-a"),
        FeedbackHttpOptions::default(),
        owner_a_pub,
    )
    .await;
    let (origin_b, auth_b, server_b) = start_server(
        &dir.path().join("server-b"),
        FeedbackHttpOptions::default(),
        owner_b_pub,
    )
    .await;
    for auth in [&auth_a, &auth_b] {
        auth.register_machine(
            "vm-1",
            StandaloneMachine {
                public_key: vm_pub.clone(),
                expires_at: None,
            },
        )
        .unwrap();
    }

    // Queue a confidential report with transcript bound to service A.
    let mut secret_for_a = sample_report("s-secret", "confidential transcript for A", "a-only-1");
    secret_for_a.reporter.machine = Some("vm-1".into());
    local_store
        .enqueue_outbox_for_target(&secret_for_a, Some(&origin_a), 1_000)
        .unwrap();

    // Switch remote to service B and flush: B MUST receive nothing, entry stays pending for A.
    let client_b = RemoteFeedbackClient::new(RemoteFeedbackConfig {
        url: origin_b.clone(),
        auth: RemoteFeedbackAuth::DeviceFile(vm_file.clone()),
        machine: None,
    })
    .unwrap();
    let flush_b = client_b.flush_outbox_async(&local_store).await.unwrap();
    assert_eq!((flush_b.sent, flush_b.pending, flush_b.failed), (0, 1, 0));

    let b_count = tokio::task::spawn_blocking({
        let origin_b = origin_b.clone();
        let owner_b_file = owner_b_file.clone();
        move || {
            let owner = RemoteFeedbackClient::new(RemoteFeedbackConfig {
                url: origin_b,
                auth: RemoteFeedbackAuth::DeviceFile(owner_b_file),
                machine: None,
            })
            .unwrap();
            owner.stats().unwrap().reports
        }
    })
    .await
    .unwrap();
    assert_eq!(
        b_count, 0,
        "service B must not receive reports queued for A"
    );

    // Switch back to service A: queued report + transcript flushes to A once.
    let client_a = RemoteFeedbackClient::new(RemoteFeedbackConfig {
        url: origin_a.clone(),
        auth: RemoteFeedbackAuth::DeviceFile(vm_file),
        machine: None,
    })
    .unwrap();
    let flush_a = client_a.flush_outbox_async(&local_store).await.unwrap();
    assert_eq!((flush_a.sent, flush_a.pending, flush_a.failed), (1, 0, 0));

    let a_transcript = tokio::task::spawn_blocking({
        let origin_a = origin_a.clone();
        let owner_a_file = owner_a_file.clone();
        move || {
            let owner = RemoteFeedbackClient::new(RemoteFeedbackConfig {
                url: origin_a,
                auth: RemoteFeedbackAuth::DeviceFile(owner_a_file),
                machine: None,
            })
            .unwrap();
            let page = owner.list(&FeedbackQuery::default()).unwrap();
            assert_eq!(page.items.len(), 1);
            let item = owner.get(page.items[0].id).unwrap();
            owner
                .get_transcript(&GetTranscriptRequest {
                    item: item.id,
                    occurrence: item.occurrences[0].id,
                })
                .unwrap()
                .text
        }
    })
    .await
    .unwrap();
    assert_eq!(a_transcript, "confidential transcript for A");

    server_a.abort();
    server_b.abort();
}

#[tokio::test]
async fn permanent_outbox_failures_quarantine_and_never_starve_later_valid_reports() {
    let dir = tempfile::tempdir().unwrap();
    let local_store = FeedbackStore::open_in_state_dir(&dir.path().join("local")).unwrap();
    let owner_file = dir.path().join("owner.json");
    let vm_file = dir.path().join("vm.json");
    let owner_pub = write_device_file(&owner_file, "https://a.example", "owner").unwrap();
    let vm_pub = write_device_file(&vm_file, "https://a.example", "vm-q").unwrap();

    let (origin, auth, server) = start_server(
        &dir.path().join("server"),
        FeedbackHttpOptions::default(),
        owner_pub,
    )
    .await;
    auth.register_machine(
        "vm-q",
        StandaloneMachine {
            public_key: vm_pub,
            expires_at: None,
        },
    )
    .unwrap();

    let client = RemoteFeedbackClient::new(RemoteFeedbackConfig {
        url: origin.clone(),
        auth: RemoteFeedbackAuth::DeviceFile(vm_file),
        machine: None,
    })
    .unwrap();

    // Pre-file 65 reports with ids conflict-0..conflict-64 on the server so conflicting payloads
    // with the same delivery_ids trigger permanent 409 Conflict rejections.
    for i in 0..65u32 {
        let mut r = sample_report(&format!("s-pre-{i}"), "orig", &format!("conflict-{i}"));
        r.reporter.machine = Some("vm-q".into());
        client.report_async(&r).await.unwrap();
    }

    // Queue 65 conflicting reports (exceeding the 64-row batch size) followed by 1 valid report.
    for i in 0..65u32 {
        let mut bad = sample_report(&format!("s-bad-{i}"), "tampered", &format!("conflict-{i}"));
        bad.report.title = format!("conflicting title {i}");
        bad.reporter.machine = Some("vm-q".into());
        local_store
            .enqueue_outbox_for_target(&bad, Some(&origin), 10_000 + u64::from(i))
            .unwrap();
    }
    let mut valid = sample_report("s-good-66", "good transcript", "valid-66");
    valid.report.fingerprint = Some("tool_error:valid_66:internal".into());
    valid.report.title = "valid 66th report".into();
    valid.reporter.machine = Some("vm-q".into());
    local_store
        .enqueue_outbox_for_target(&valid, Some(&origin), 20_000)
        .unwrap();

    let flush = client
        .flush_outbox_at_async(&local_store, 30_000)
        .await
        .unwrap();
    assert_eq!(flush.sent, 1, "66th valid report must drain cleanly");
    assert_eq!(flush.pending, 0, "no pending rows should remain");
    assert_eq!(
        flush.quarantined, 65,
        "all 65 permanent conflicts quarantined"
    );
    assert!(flush.last_error.is_some());

    // A second flush does zero retries against the quarantined rows.
    let second = client
        .flush_outbox_at_async(&local_store, 40_000)
        .await
        .unwrap();
    assert_eq!((second.sent, second.failed, second.quarantined), (0, 0, 65));

    server.abort();
}

#[tokio::test]
async fn standalone_revocation_survives_failed_save_and_commits_on_retry() {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("machines.json");
    let owner_file = dir.path().join("owner.json");
    let vm_file = dir.path().join("vm-r.json");
    let owner_pub = write_device_file(&owner_file, "https://r.example", "owner").unwrap();
    let vm_pub = write_device_file(&vm_file, "https://r.example", "vm-r").unwrap();

    let auth = StandaloneAuth::open(
        "https://r.example".into(),
        BTreeMap::from([("owner".to_owned(), owner_pub.clone())]),
        None,
        Some(registry_path.clone()),
        Arc::new(now_secs),
    )
    .unwrap();
    auth.register_machine(
        "vm-r",
        StandaloneMachine {
            public_key: vm_pub,
            expires_at: None,
        },
    )
    .unwrap();
    assert!(auth.list_machines().contains_key("vm-r"));

    // Simulate persistence failure by blocking the staging path `machines.new` with a directory.
    let staged_blocker = registry_path.with_extension("new");
    std::fs::create_dir(&staged_blocker).unwrap();
    assert_eq!(auth.remove_machine("vm-r"), Err("registry_not_saved"));
    // Machine is immediately removed from active list even though disk write failed.
    assert!(!auth.list_machines().contains_key("vm-r"));

    // Restore writability and retry: retry MUST commit the deletion to disk and return Ok(true).
    std::fs::remove_dir(&staged_blocker).unwrap();
    assert_eq!(auth.remove_machine("vm-r"), Ok(true));

    // Reopening from disk must NOT reload the revoked machine.
    let reopened = StandaloneAuth::open(
        "https://r.example".into(),
        BTreeMap::from([("owner".to_owned(), owner_pub)]),
        None,
        Some(registry_path),
        Arc::new(now_secs),
    )
    .unwrap();
    assert!(!reopened.list_machines().contains_key("vm-r"));
}

#[tokio::test]
async fn remote_hosting_applies_non_default_session_and_daily_caps() {
    let dir = tempfile::tempdir().unwrap();
    let owner_file = dir.path().join("owner.json");
    let vm_a_file = dir.path().join("vm-a.json");
    let vm_b_file = dir.path().join("vm-b.json");
    let owner_pub = write_device_file(&owner_file, "https://c.example", "owner").unwrap();
    let vm_a_pub = write_device_file(&vm_a_file, "https://c.example", "vm-a").unwrap();
    let vm_b_pub = write_device_file(&vm_b_file, "https://c.example", "vm-b").unwrap();

    let (origin, auth, server) = start_server(
        &dir.path().join("server"),
        FeedbackHttpOptions {
            policy: ReportPolicy {
                max_new_per_session: 1,
                max_new_per_day: 2,
                ..ReportPolicy::default()
            },
            agent_resolution_disabled: false,
        },
        owner_pub,
    )
    .await;
    auth.register_machine(
        "vm-a",
        StandaloneMachine {
            public_key: vm_a_pub,
            expires_at: None,
        },
    )
    .unwrap();
    auth.register_machine(
        "vm-b",
        StandaloneMachine {
            public_key: vm_b_pub,
            expires_at: None,
        },
    )
    .unwrap();

    let vm_a = RemoteFeedbackClient::new(RemoteFeedbackConfig {
        url: origin.clone(),
        auth: RemoteFeedbackAuth::DeviceFile(vm_a_file),
        machine: None,
    })
    .unwrap();
    let vm_b = RemoteFeedbackClient::new(RemoteFeedbackConfig {
        url: origin,
        auth: RemoteFeedbackAuth::DeviceFile(vm_b_file),
        machine: None,
    })
    .unwrap();

    let make = |session: &str, tool: &str, id: &str| {
        let mut r = sample_report(session, "tx", id);
        r.report.title = format!("{tool} failed");
        r.report.fingerprint = Some(format!("tool_error:{tool}:internal"));
        r
    };
    assert_eq!(
        vm_a.report_async(&make("s-1", "t1", "d1"))
            .await
            .unwrap()
            .state,
        ReportState::Filed
    );
    // Same session on vm-a hits non-default max_new_per_session = 1.
    assert_eq!(
        vm_a.report_async(&make("s-1", "t2", "d2"))
            .await
            .unwrap()
            .state,
        ReportState::Held
    );
    // Second machine gets its own session slot and hits max_new_per_day = 2 globally.
    assert_eq!(
        vm_b.report_async(&make("s-1", "t3", "d3"))
            .await
            .unwrap()
            .state,
        ReportState::Filed
    );
    let held_day = vm_b.report_async(&make("s-2", "t4", "d4")).await.unwrap();
    assert_eq!(held_day.state, ReportState::Held);
    assert!(held_day.message.contains("max_new_per_day"));

    server.abort();
}

#[tokio::test]
async fn imported_reports_from_source_via_machine_collector_preserve_provenance_online_offline_and_repeat()
 {
    let dir = tempfile::tempdir().unwrap();
    let owner_file = dir.path().join("owner.json");
    let collector_file = dir.path().join("collector-c.json");
    let owner_pub = write_device_file(&owner_file, "https://m.example", "owner").unwrap();
    let collector_pub =
        write_device_file(&collector_file, "https://m.example", "collector-c").unwrap();

    let (origin, auth, server) = start_server(
        &dir.path().join("server"),
        FeedbackHttpOptions::default(),
        owner_pub,
    )
    .await;
    auth.register_machine(
        "collector-c",
        StandaloneMachine {
            public_key: collector_pub,
            expires_at: None,
        },
    )
    .unwrap();

    let owner = Arc::new(
        RemoteFeedbackClient::new(RemoteFeedbackConfig {
            url: origin.clone(),
            auth: RemoteFeedbackAuth::DeviceFile(owner_file),
            machine: None,
        })
        .unwrap(),
    );
    let collector = RemoteFeedbackClient::new(RemoteFeedbackConfig {
        url: origin.clone(),
        auth: RemoteFeedbackAuth::DeviceFile(collector_file),
        machine: None,
    })
    .unwrap();

    // 1. Online collection of an imported report from source-s via machine-scoped collector-c.
    let mut online_imported = sample_report("s-online", "online tx from S", "source-s:online-1");
    online_imported.imported = true;
    online_imported.reporter.machine = Some("source-s".into());
    online_imported.reporter.collected_by = None;

    let first = collector.report_async(&online_imported).await.unwrap();
    assert_eq!(first.state, ReportState::Filed);
    let item_id = first.item.unwrap();

    // Repeat pull is idempotent and preserves a single occurrence attributed to source-s.
    let repeat = collector.report_async(&online_imported).await.unwrap();
    assert_eq!(repeat.report, first.report);

    let owner_get = |id| {
        let owner = Arc::clone(&owner);
        async move {
            tokio::task::spawn_blocking(move || owner.get(id))
                .await
                .unwrap()
        }
    };
    let item = owner_get(item_id).await.unwrap();
    assert_eq!(item.occurrences.len(), 1);
    assert_eq!(
        item.occurrences[0].reporter.machine.as_deref(),
        Some("source-s")
    );
    assert_eq!(
        item.occurrences[0].reporter.collected_by.as_deref(),
        Some("collector-c")
    );

    // 2. Offline collection queued in collector-c's outbox with sender_machine = collector-c and
    //    originating machine = source-s must flush when collector-c syncs, then stay idempotent on
    //    repeat pull.
    let local_collector =
        FeedbackStore::open_in_state_dir(&dir.path().join("collector-local")).unwrap();
    let mut offline_imported =
        sample_report("s-offline", "offline tx from S", "source-s:offline-1");
    offline_imported.imported = true;
    offline_imported.report.title = "workspace watcher crashed".into();
    offline_imported.report.what_happened =
        "file watcher exited unexpectedly on inotify overflow".into();
    offline_imported.report.expected = Some("watcher continues tracking edits".into());
    offline_imported.report.evidence = Some("errno ENOSPC on inotify_add_watch".into());
    offline_imported.report.area = Some("filesystem".into());
    offline_imported.report.fingerprint = Some("tool_error:fs_watcher:enospc".into());
    offline_imported.reporter.machine = Some("source-s".into());
    offline_imported.reporter.collected_by = None;

    local_collector
        .enqueue_outbox_for_sender(
            &offline_imported,
            Some(&origin),
            collector.machine_name().as_deref(),
            1_000,
        )
        .unwrap();
    let flushed = collector
        .flush_outbox_at_async(&local_collector, 2_000)
        .await
        .unwrap();
    assert_eq!(flushed.sent, 1);
    assert_eq!(flushed.pending, 0);
    assert_eq!(flushed.quarantined, 0);

    // Repeat pull of the exact same offline report stays idempotent (still 1 occurrence for source-s).
    let repeat_offline = collector.report_async(&offline_imported).await.unwrap();
    let offline_item = owner_get(repeat_offline.item.unwrap()).await.unwrap();
    assert_eq!(offline_item.occurrences.len(), 1);
    assert_eq!(
        offline_item.occurrences[0].reporter.machine.as_deref(),
        Some("source-s")
    );
    assert_eq!(
        offline_item.occurrences[0].reporter.collected_by.as_deref(),
        Some("collector-c")
    );

    // 3. Anti-spoofing stays enforced on non-imported reports: claiming another machine or forging
    //    collected_by is overwritten with the authenticated machine identity.
    let mut spoof = sample_report("s-spoof", "direct tx", "collector-c:spoof-1");
    spoof.imported = false;
    spoof.report.title = "terminal resize froze layout".into();
    spoof.report.what_happened = "shrinking terminal pane to 10 columns stalled rendering".into();
    spoof.report.expected = Some("layout degrades smoothly at narrow width".into());
    spoof.report.evidence = Some("render loop blocked on width=10".into());
    spoof.report.area = Some("tui".into());
    spoof.report.fingerprint = Some("tool_error:tui_layout:narrow_stall".into());
    spoof.reporter.machine = Some("victim-machine".into());
    spoof.reporter.collected_by = Some("forged-collector".into());
    let spoof_receipt = collector.report_async(&spoof).await.unwrap();
    let spoof_item = owner_get(spoof_receipt.item.unwrap()).await.unwrap();
    assert_eq!(
        spoof_item.occurrences[0].reporter.machine.as_deref(),
        Some("collector-c")
    );
    assert_eq!(spoof_item.occurrences[0].reporter.collected_by, None);

    server.abort();
}

#[tokio::test]
async fn temporary_credential_file_failure_keeps_outbox_pending_and_syncs_once_restored() {
    use std::io::Write as _;

    let dir = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let origin = format!("http://{addr}");
    let server_store = Arc::new(Mutex::new(
        FeedbackStore::open_in_state_dir(&dir.path().join("server")).unwrap(),
    ));
    let auth = Arc::new(
        StandaloneAuth::open(
            origin.clone(),
            BTreeMap::new(),
            Some("valid-owner-token"),
            None,
            Arc::new(now_secs),
        )
        .unwrap(),
    );
    let app = standalone_router(
        Arc::clone(&server_store),
        FeedbackHttpOptions::default(),
        auth,
        system_clock_ms(),
    );
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let token_path = dir.path().join("owner.token");
    let client = RemoteFeedbackClient::new(RemoteFeedbackConfig {
        url: origin.clone(),
        auth: RemoteFeedbackAuth::TokenFile(token_path.clone()),
        machine: None,
    })
    .unwrap();

    let local = FeedbackStore::open_in_state_dir(&dir.path().join("local")).unwrap();
    let mut queued = sample_report("s-cred", "important transcript", "cred-recovery-1");
    queued.reporter.machine = Some("laptop".into());
    local
        .enqueue_outbox_for_sender(&queued, Some(&origin), None, 1_000)
        .unwrap();

    // Token file is temporarily missing: flush must stop with a recoverable diagnostic and MUST
    // NOT quarantine the queued report.
    let missing_pass = client.flush_outbox_at_async(&local, 10_000).await.unwrap();
    assert_eq!(missing_pass.sent, 0);
    assert_eq!(missing_pass.failed, 1);
    assert_eq!(missing_pass.pending, 1);
    assert_eq!(missing_pass.quarantined, 0);
    assert!(
        missing_pass
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("token file unavailable")),
        "{:?}",
        missing_pass.last_error
    );

    // Restore the private token file and sync immediately at the same timestamp: drains once.
    let options = bcode_confined_fs::OpenOptions::new()
        .write(true)
        .private(true)
        .creation(bcode_confined_fs::Creation::New);
    let mut file = bcode_confined_fs::open_file_path(&token_path, options).unwrap();
    file.write_all(b"valid-owner-token\n").unwrap();
    file.sync_all().unwrap();
    drop(file);

    let restored_pass = client.flush_outbox_at_async(&local, 10_000).await.unwrap();
    assert_eq!(restored_pass.sent, 1);
    assert_eq!(restored_pass.failed, 0);
    assert_eq!(restored_pass.pending, 0);
    assert_eq!(restored_pass.quarantined, 0);

    // Second pass sends nothing; server has exactly 1 occurrence.
    let second_pass = client.flush_outbox_at_async(&local, 10_001).await.unwrap();
    assert_eq!(second_pass.sent, 0);
    assert_eq!(second_pass.pending, 0);

    let items = server_store
        .lock()
        .unwrap()
        .list(&FeedbackQuery::default())
        .unwrap();
    assert_eq!(items.items.len(), 1);
    let full = server_store.lock().unwrap().get(items.items[0].id).unwrap();
    assert_eq!(full.occurrences.len(), 1);

    server.abort();
}

#[tokio::test]
async fn legacy_unbound_outbox_rows_are_quarantined_never_forwarded_and_still_export() {
    let dir = tempfile::tempdir().unwrap();
    let owner_file = dir.path().join("owner.json");
    let owner_pub = write_device_file(&owner_file, "https://m.example", "owner").unwrap();
    let (origin, _auth, server) = start_server(
        &dir.path().join("server"),
        FeedbackHttpOptions::default(),
        owner_pub,
    )
    .await;
    let owner = RemoteFeedbackClient::new(RemoteFeedbackConfig {
        url: origin,
        auth: RemoteFeedbackAuth::DeviceFile(owner_file),
        machine: None,
    })
    .unwrap();

    // Enqueue a legacy unbound row (`target_origin = NULL`).
    let local = FeedbackStore::open_in_state_dir(&dir.path().join("local")).unwrap();
    let legacy = sample_report("s-legacy", "legacy unbound transcript", "legacy-1");
    local.enqueue_outbox(&legacy, 1_000).unwrap();

    // Flush must NOT forward the unbound row and must quarantine it with an actionable message so
    // it does not stay stuck as unreachable `pending`.
    let flushed = owner.flush_outbox_at_async(&local, 2_000).await.unwrap();
    assert_eq!(flushed.sent, 0);
    assert_eq!(flushed.pending, 0);
    assert_eq!(flushed.quarantined, 1);
    assert!(
        flushed
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("no bound target origin")),
        "{:?}",
        flushed.last_error
    );

    // Remote server received nothing.
    let remote_items = tokio::task::spawn_blocking(move || owner.list(&FeedbackQuery::default()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(remote_items.items, Vec::new());

    // Local export still preserves the report, transcript, and destination_unknown flag so pull
    // collection fails closed and never forwards it to another remote.
    let exported = local
        .export_reports(&bcode_feedback_models::ExportReportsRequest::default())
        .unwrap();
    assert_eq!(exported.reports.len(), 1);
    assert_eq!(exported.reports[0].target_origin, None);
    assert!(exported.reports[0].destination_unknown);
    assert_eq!(
        exported.reports[0]
            .transcript
            .as_ref()
            .map(|t| t.text.as_str()),
        Some("legacy unbound transcript")
    );

    server.abort();
}

#[tokio::test]
async fn non_owner_machine_collector_syncs_preserved_cross_target_report_with_sender_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let owner_file = dir.path().join("owner.json");
    let collector_file = dir.path().join("collector-c.json");
    let other_machine_file = dir.path().join("other-m2.json");
    let owner_pub = write_device_file(&owner_file, "https://a.example", "owner").unwrap();
    let collector_pub =
        write_device_file(&collector_file, "https://a.example", "collector-c").unwrap();
    let other_pub =
        write_device_file(&other_machine_file, "https://a.example", "other-m2").unwrap();

    let (origin_a, auth_a, server_a) = start_server(
        &dir.path().join("server-a"),
        FeedbackHttpOptions::default(),
        owner_pub,
    )
    .await;
    auth_a
        .register_machine(
            "collector-c",
            StandaloneMachine {
                public_key: collector_pub,
                expires_at: None,
            },
        )
        .unwrap();
    auth_a
        .register_machine(
            "other-m2",
            StandaloneMachine {
                public_key: other_pub,
                expires_at: None,
            },
        )
        .unwrap();

    let local = FeedbackStore::open_in_state_dir(&dir.path().join("collector-local")).unwrap();
    // 1. Preserved cross-target imported report from source-s bound to origin A (sender = None).
    let mut preserved = sample_report("s-preserved", "tx from source-s", "source-s:preserved-1");
    preserved.imported = true;
    preserved.reporter.machine = Some("source-s".into());
    preserved.target_origin = Some(origin_a.clone());
    local
        .enqueue_outbox_for_sender(&preserved, Some(&origin_a), None, 1_000)
        .unwrap();

    // 2. Direct report bound to other-m2 (sender = Some("other-m2")) must remain isolated from
    //    collector-c.
    let mut other_direct = sample_report("s-other", "tx from other-m2", "other-m2:direct-1");
    other_direct.imported = false;
    other_direct.report.title = "other machine distinct issue".into();
    other_direct.report.what_happened = "distinct failure on other-m2".into();
    other_direct.report.expected = Some("normal execution".into());
    other_direct.report.evidence = Some("exit code 42".into());
    other_direct.report.area = Some("shell".into());
    other_direct.report.fingerprint = Some("tool_error:shell:exit42".into());
    other_direct.reporter.machine = Some("other-m2".into());
    local
        .enqueue_outbox_for_sender(&other_direct, Some(&origin_a), Some("other-m2"), 1_500)
        .unwrap();

    // Non-owner collector-c switches to A and flushes: syncs preserved source-s report once,
    // retains source-s attribution + collector-c sender, and leaves other-m2's row untouched.
    let collector = RemoteFeedbackClient::new(RemoteFeedbackConfig {
        url: origin_a.clone(),
        auth: RemoteFeedbackAuth::DeviceFile(collector_file),
        machine: None,
    })
    .unwrap();
    let flush_one = collector
        .flush_outbox_at_async(&local, 2_000)
        .await
        .unwrap();
    assert_eq!(flush_one.sent, 1);
    assert_eq!(flush_one.pending, 1);
    assert!(!flush_one.owner_access);

    // Second pass sends 0 (synced exactly once; other-m2's row stays isolated).
    let flush_two = collector
        .flush_outbox_at_async(&local, 3_000)
        .await
        .unwrap();
    assert_eq!(flush_two.sent, 0);
    assert_eq!(flush_two.pending, 1);

    let owner = Arc::new(
        RemoteFeedbackClient::new(RemoteFeedbackConfig {
            url: origin_a,
            auth: RemoteFeedbackAuth::DeviceFile(owner_file),
            machine: None,
        })
        .unwrap(),
    );
    let owner_list = Arc::clone(&owner);
    let items = tokio::task::spawn_blocking(move || owner_list.list(&FeedbackQuery::default()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(items.items.len(), 1);
    let item_id = items.items[0].id;
    let full = tokio::task::spawn_blocking(move || owner.get(item_id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(full.occurrences.len(), 1);
    assert_eq!(
        full.occurrences[0].reporter.machine.as_deref(),
        Some("source-s")
    );
    assert_eq!(
        full.occurrences[0].reporter.collected_by.as_deref(),
        Some("collector-c")
    );

    server_a.abort();
}

#[tokio::test]
async fn standalone_http_runtime_store_errors_hide_host_paths_and_sqlite_internals() {
    use base64::Engine as _;

    let dir = tempfile::tempdir().unwrap();
    let sentinel_state = dir.path().join("sentinel-secret-host-dir");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let store = Arc::new(Mutex::new(
        FeedbackStore::open_in_state_dir(&sentinel_state).unwrap(),
    ));
    let item = store
        .lock()
        .unwrap()
        .record(
            &RecordFeedbackRequest {
                app: "bcode".into(),
                text: "seed item for attachment path error".into(),
                facets: Vec::new(),
            },
            1_000,
        )
        .unwrap();

    // Replace the attachments directory with a regular file so attaching triggers a real
    // `FeedbackStoreError::Path` containing `sentinel-secret-host-dir`.
    let attachments_blocker = sentinel_state.join("feedback").join("attachments");
    std::fs::write(&attachments_blocker, b"not-a-directory").unwrap();

    let machine_file = dir.path().join("vm-err.json");
    let machine_pub = write_device_file(&machine_file, "https://m.example", "vm-err").unwrap();
    let auth = Arc::new(
        StandaloneAuth::open(
            origin.clone(),
            BTreeMap::new(),
            Some("owner-secret-token"),
            None,
            Arc::new(now_secs),
        )
        .unwrap(),
    );
    auth.register_machine(
        "vm-err",
        StandaloneMachine {
            public_key: machine_pub,
            expires_at: None,
        },
    )
    .unwrap();
    let app = standalone_router(
        Arc::clone(&store),
        FeedbackHttpOptions::default(),
        auth,
        system_clock_ms(),
    );
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let http = reqwest::Client::new();
    let resp = http
        .post(format!("{origin}/v1/feedback/items/{}/attach", item.id))
        .bearer_auth("owner-secret-token")
        .json(&serde_json::json!({
            "name": "clip.txt",
            "media_type": "text/plain",
            "description": null,
            "sensitive": false,
            "content_base64": base64::engine::general_purpose::STANDARD.encode(b"hello"),
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::INTERNAL_SERVER_ERROR);
    let raw = resp.text().await.unwrap();
    assert!(
        !raw.contains("sentinel-secret-host-dir") && !raw.contains("attachments"),
        "5xx HTTP body leaked host path: {raw}"
    );
    let body: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(body["code"], "store_unavailable");
    assert_eq!(body["message"], "feedback store is temporarily unavailable");

    // Corrupt the database file on disk and verify a machine-scoped caller hitting a runtime DB
    // error also gets only the normalized 500 JSON body (no SQLite details or host paths).
    let db_file = sentinel_state.join("feedback").join("feedback.db");
    std::fs::write(&db_file, b"NOT A VALID SQLITE DATABASE HEADER").unwrap();
    let machine_client = RemoteFeedbackClient::new(RemoteFeedbackConfig {
        url: origin.clone(),
        auth: RemoteFeedbackAuth::DeviceFile(machine_file.clone()),
        machine: None,
    })
    .unwrap();
    // Machine client maps 500 to Offline without exposing any server internals.
    let err = machine_client
        .report_async(&sample_report("s-db-err", "tx", "db-err-1"))
        .await
        .unwrap_err();
    assert!(err.is_offline(), "{err}");

    // Also inspect the raw HTTP 500 JSON body returned to an authenticated machine token directly.
    let raw_machine_resp = {
        let device: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&machine_file).unwrap()).unwrap();
        let seed: [u8; 32] = serde_json::from_value(device["seed"].clone()).unwrap();
        let pkcs8: [u8; 16] = [
            0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22,
            0x04, 0x20,
        ];
        let key = jsonwebtoken::EncodingKey::from_ed_der(&[pkcs8.as_slice(), &seed].concat());
        let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::EdDSA);
        header.kid = Some("vm-err".into());
        let now = now_secs();
        let statement = serde_json::json!({
            "iss": "vm-err",
            "aud": origin,
            "iat": now,
            "exp": now + 60,
            "jti": "runtime-err-check-1",
        });
        let assertion = jsonwebtoken::encode(&header, &statement, &key).unwrap();
        let tok: serde_json::Value = http
            .post(format!("{origin}/v1/token"))
            .bearer_auth(assertion)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let bearer = tok["token"].as_str().unwrap();
        http.post(format!("{origin}/v1/feedback/reports"))
            .bearer_auth(bearer)
            .json(&sample_report("s-db-err-raw", "tx", "db-err-2"))
            .send()
            .await
            .unwrap()
    };
    assert_eq!(
        raw_machine_resp.status(),
        reqwest::StatusCode::INTERNAL_SERVER_ERROR
    );
    let raw_machine_body = raw_machine_resp.text().await.unwrap();
    assert!(
        !raw_machine_body.contains("sentinel-secret-host-dir")
            && !raw_machine_body.to_ascii_lowercase().contains("sqlite")
            && !raw_machine_body.contains("not a database"),
        "machine 5xx HTTP body leaked internal details: {raw_machine_body}"
    );
    let machine_json: serde_json::Value = serde_json::from_str(&raw_machine_body).unwrap();
    assert_eq!(machine_json["code"], "store_unavailable");
    assert_eq!(
        machine_json["message"],
        "feedback store is temporarily unavailable"
    );

    server.abort();
}

#[tokio::test]
async fn configured_machine_alias_matches_authenticated_identity_across_collection_and_direct_flush()
 {
    let dir = tempfile::tempdir().unwrap();
    let owner_file = dir.path().join("owner.json");
    let source_file = dir.path().join("vm-canonical.json");
    let collector_file = dir.path().join("collector.json");
    let owner_pub = write_device_file(&owner_file, "https://alias.example", "owner").unwrap();

    let (origin, _auth, server) = start_server(
        &dir.path().join("server"),
        FeedbackHttpOptions::default(),
        owner_pub,
    )
    .await;
    let source_pub = write_device_file(&source_file, &origin, "vm-canonical").unwrap();
    let collector_pub = write_device_file(&collector_file, &origin, "collector-vm").unwrap();

    let owner_client = RemoteFeedbackClient::new(RemoteFeedbackConfig {
        url: origin.clone(),
        auth: RemoteFeedbackAuth::DeviceFile(owner_file),
        machine: None,
    })
    .unwrap();
    register_machine(&owner_client, "vm-canonical", &source_pub, None)
        .await
        .unwrap();
    register_machine(&owner_client, "collector-vm", &collector_pub, None)
        .await
        .unwrap();

    // Source machine has a differing configured alias ("friendly-alias") alongside its registered
    // DeviceFile identity ("vm-canonical").
    let source_client = RemoteFeedbackClient::new(RemoteFeedbackConfig {
        url: origin.clone(),
        auth: RemoteFeedbackAuth::DeviceFile(source_file),
        machine: Some("friendly-alias".into()),
    })
    .unwrap();
    assert_eq!(
        source_client.authenticated_machine_name().as_deref(),
        Some("vm-canonical")
    );
    assert_eq!(
        source_client.machine_name().as_deref(),
        Some("vm-canonical")
    );

    let collector_client = RemoteFeedbackClient::new(RemoteFeedbackConfig {
        url: origin.clone(),
        auth: RemoteFeedbackAuth::DeviceFile(collector_file),
        machine: None,
    })
    .unwrap();

    // 1. Source machine queues two offline reports + transcripts:
    //    (a) one with its configured alias (`friendly-alias`), and
    //    (b) one explicitly supplying a third machine name (`third-machine`).
    //    Both are direct (`imported: false`) and canonicalize to `vm-canonical`.
    let source_local = FeedbackStore::open_in_state_dir(&dir.path().join("source-local")).unwrap();
    let mut offline_alias = sample_report(
        "sess-alias-1",
        "transcript preserved once across pull and flush",
        "canonical-del-1",
    );
    offline_alias.reporter.machine = Some("friendly-alias".into());
    source_client.canonicalize_direct_report(&mut offline_alias);
    source_local
        .enqueue_outbox_for_sender(
            &offline_alias,
            Some(&origin),
            source_client.machine_name().as_deref(),
            1_000,
        )
        .unwrap();

    let mut offline_third = sample_report(
        "sess-third-1",
        "third machine transcript preserved once across pull and flush",
        "canonical-third-del-1",
    );
    offline_third.report.title = "third machine direct provenance conflict".into();
    offline_third.report.what_happened =
        "direct report specified an unrelated third machine".into();
    offline_third.report.fingerprint = Some("tool_error:third_machine:dedup".into());
    offline_third.reporter.machine = Some("third-machine".into());
    offline_third.reporter.collected_by = Some("stale-collector".into());
    source_client.canonicalize_direct_report(&mut offline_third);
    source_local
        .enqueue_outbox_for_sender(
            &offline_third,
            Some(&origin),
            source_client.machine_name().as_deref(),
            1_100,
        )
        .unwrap();

    // Verify `canonicalize_direct_report` never modifies imported reports (`imported: true`).
    let mut imported_third = sample_report(
        "sess-imported-third",
        "imported third machine transcript",
        "imported-third-del-1",
    );
    imported_third.report.title = "genuine imported report from third machine".into();
    imported_third.report.what_happened =
        "collector imported report preserving third machine".into();
    imported_third.report.fingerprint = Some("tool_error:third_machine:imported".into());
    imported_third.reporter.machine = Some("third-machine".into());
    imported_third.imported = true;
    source_client.canonicalize_direct_report(&mut imported_third);
    assert_eq!(
        imported_third.reporter.machine.as_deref(),
        Some("third-machine")
    );

    // 2. Collector exports from source's local store and imports (`imported: true`) to the shared
    //    service BEFORE source comes back online.
    let exported = source_local
        .export_reports(&bcode_feedback_models::ExportReportsRequest::default())
        .unwrap();
    assert_eq!(exported.reports.len(), 2);
    let mut pulled_items = Vec::new();
    for entry in exported.reports {
        assert_eq!(entry.reporter.machine.as_deref(), Some("vm-canonical"));
        assert_eq!(entry.reporter.collected_by, None);
        let imported_req = ReportFeedbackRequest {
            report: entry.report,
            reporter: entry.reporter,
            delivery_id: entry.delivery_id,
            transcript: entry.transcript,
            reported_at_ms: Some(entry.at_ms),
            imported: true,
            target_origin: entry.target_origin,
            destination_unknown: entry.destination_unknown,
            session_authority: entry.session_authority,
        };
        let pull_receipt = collector_client.report_async(&imported_req).await.unwrap();
        assert_eq!(pull_receipt.state, ReportState::Filed);
        assert!(!pull_receipt.replayed);
        pulled_items.push(pull_receipt.item.expect("item filed"));
    }
    let imported_third_receipt = collector_client
        .report_async(&imported_third)
        .await
        .unwrap();
    assert_eq!(imported_third_receipt.state, ReportState::Filed);
    let imported_third_item_id = imported_third_receipt.item.expect("imported third filed");

    // 3. Source machine comes back online and flushes its local outbox directly (`imported: false`).
    //    Because direct delivery and outbox export share canonical identity `vm-canonical`, both
    //    flushes deduplicate idempotently instead of creating duplicate occurrences.
    let flushed = source_client
        .flush_outbox_at_async(&source_local, 2_000)
        .await
        .unwrap();
    assert_eq!(
        (
            flushed.sent,
            flushed.pending,
            flushed.failed,
            flushed.quarantined
        ),
        (2, 0, 0, 0)
    );

    // 4. Verify shared store has EXACTLY one occurrence per report, canonical machine identity
    //    for direct reports, preserved `third-machine` provenance for the imported report, and
    //    intact transcripts.
    let (alias_item, alias_tx, third_item, third_tx, imported_third_item) =
        tokio::task::spawn_blocking(move || {
            let alias_item = owner_client.get(pulled_items[0]).unwrap();
            let alias_tx = owner_client
                .get_transcript(&GetTranscriptRequest {
                    item: pulled_items[0],
                    occurrence: alias_item.occurrences[0].id,
                })
                .unwrap();
            let third_item = owner_client.get(pulled_items[1]).unwrap();
            let third_tx = owner_client
                .get_transcript(&GetTranscriptRequest {
                    item: pulled_items[1],
                    occurrence: third_item.occurrences[0].id,
                })
                .unwrap();
            let imported_third_item = owner_client.get(imported_third_item_id).unwrap();
            (
                alias_item,
                alias_tx,
                third_item,
                third_tx,
                imported_third_item,
            )
        })
        .await
        .unwrap();
    for (item, tx, expected_tx) in [
        (
            alias_item,
            alias_tx,
            "transcript preserved once across pull and flush",
        ),
        (
            third_item,
            third_tx,
            "third machine transcript preserved once across pull and flush",
        ),
    ] {
        assert_eq!(item.occurrences.len(), 1);
        assert_eq!(item.occurrences[0].repeat_count, 1);
        assert_eq!(
            item.occurrences[0].reporter.machine.as_deref(),
            Some("vm-canonical")
        );
        assert_eq!(
            item.occurrences[0].reporter.collected_by.as_deref(),
            Some("collector-vm")
        );
        assert_eq!(tx.text, expected_tx);
    }
    assert_eq!(imported_third_item.occurrences.len(), 1);
    assert_eq!(
        imported_third_item.occurrences[0]
            .reporter
            .machine
            .as_deref(),
        Some("third-machine")
    );
    assert_eq!(
        imported_third_item.occurrences[0]
            .reporter
            .collected_by
            .as_deref(),
        Some("collector-vm")
    );

    server.abort();
}

#[tokio::test]
async fn remote_intake_and_notice_endpoints_require_and_enforce_session_authority() {
    use bcode_feedback_models::{
        AdjudicationStartedRequest, AdjudicationTurnEndedRequest, IntakeTurnEnding,
        LeaseAdjudicationRequest, LeaseTriageRequest, NoticeQuery, NoticesShownRequest,
        RecordFeedbackRequest, RecordForTriageRequest, StartedTriageQuery, TriageIntent,
        TriageStartedRequest, TriageTurnEndedRequest,
    };

    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Mutex::new(
        FeedbackStore::open_in_state_dir(&dir.path().join("server-state")).unwrap(),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let origin = format!("http://{addr}");
    let auth = Arc::new(
        StandaloneAuth::open(
            origin.clone(),
            BTreeMap::new(),
            Some("owner-secret"),
            None,
            Arc::new(now_secs),
        )
        .unwrap(),
    );
    let app = standalone_router(
        Arc::clone(&store),
        FeedbackHttpOptions::default(),
        auth,
        system_clock_ms(),
    );
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let owner = RemoteFeedbackClient::new(RemoteFeedbackConfig {
        url: origin,
        auth: RemoteFeedbackAuth::BearerToken("owner-secret".into()),
        machine: None,
    })
    .unwrap();

    // Seed one triage item, one pending adjudication report, one legacy-NULL started triage, and
    // one legacy-NULL pending notice directly in the shared store.
    let auth_a = Some("store-owner-a".to_owned());
    let auth_b = Some("store-owner-b".to_owned());

    let (item_a, lease_a, report_a, batch_a, legacy_item, legacy_report) =
        tokio::task::spawn_blocking({
            let store = Arc::clone(&store);
            let auth_a = auth_a.clone();
            move || {
                let s = store.lock().unwrap();
                let item_a = s
                    .record_for_triage(
                        &RecordForTriageRequest {
                            item: RecordFeedbackRequest {
                                app: "bcode".into(),
                                text: "remote triage item A".into(),
                                facets: Vec::new(),
                            },
                            triage: TriageIntent::Requested { instructions: None },
                        },
                        1_000,
                    )
                    .unwrap()
                    .id;
                let lease_a = s
                    .lease_triage(
                        &LeaseTriageRequest {
                            id: item_a,
                            holder: "owner-a".into(),
                            lease_ms: 60_000,
                        },
                        1_000,
                    )
                    .unwrap()
                    .unwrap();

                let legacy_item = s
                    .record_for_triage(
                        &RecordForTriageRequest {
                            item: RecordFeedbackRequest {
                                app: "bcode".into(),
                                text: "legacy unattributed triage item".into(),
                                facets: Vec::new(),
                            },
                            triage: TriageIntent::Requested { instructions: None },
                        },
                        1_000,
                    )
                    .unwrap()
                    .id;
                let legacy_lease = s
                    .lease_triage(
                        &LeaseTriageRequest {
                            id: legacy_item,
                            holder: "legacy".into(),
                            lease_ms: 60_000,
                        },
                        1_000,
                    )
                    .unwrap()
                    .unwrap();
                s.triage_started(
                    &TriageStartedRequest {
                        id: legacy_item,
                        holder: legacy_lease.holder,
                        generation: legacy_lease.generation,
                        session_id: "legacy-intake".into(),
                        turn_id: "legacy-t-1".into(),
                        session_authority: None,
                    },
                    1_000,
                )
                .unwrap();

                let mut req_a = sample_report("session-a", "tx-a", "remote-auth-a-1");
                req_a.report.title = "page_list output ordering bug".into();
                req_a.report.what_happened =
                    "The page_list output is ordered strangely and hard to read.".into();
                req_a.report.fingerprint = None;
                req_a.session_authority = auth_a;
                let report_a = s
                    .report(
                        &req_a,
                        &bcode_feedback_models::ReportPolicy::default(),
                        1_000,
                    )
                    .unwrap()
                    .report;

                let mut req_legacy = sample_report("session-legacy", "tx-l", "remote-auth-l-1");
                req_legacy.report.title = "legacy unattributed notice".into();
                req_legacy.report.what_happened = "unrelated legacy report".into();
                req_legacy.report.fingerprint = Some("tool_error:legacy:remote".into());
                req_legacy.session_authority = None;
                let legacy_report = s
                    .report(
                        &req_legacy,
                        &bcode_feedback_models::ReportPolicy::default(),
                        1_050,
                    )
                    .unwrap()
                    .report;

                let mut req_pending = sample_report("session-p", "tx-p", "remote-auth-p-1");
                req_pending.report.title = "page_list ordering confusion".into();
                req_pending.report.what_happened =
                    "Results from page_list come back in a strange order.".into();
                req_pending.report.fingerprint = None;
                let pending_receipt = s
                    .report(
                        &req_pending,
                        &bcode_feedback_models::ReportPolicy::default(),
                        1_100,
                    )
                    .unwrap();
                assert_eq!(pending_receipt.state, ReportState::Pending);
                let batch_a = s
                    .lease_adjudication(
                        &LeaseAdjudicationRequest {
                            holder: "owner-a".into(),
                            lease_ms: 60_000,
                            limit: 8,
                            ignore_retry_delay: true,
                        },
                        1_100,
                    )
                    .unwrap()
                    .unwrap();
                (
                    item_a,
                    lease_a,
                    report_a,
                    batch_a,
                    legacy_item,
                    legacy_report,
                )
            }
        })
        .await
        .unwrap();

    tokio::task::spawn_blocking(move || {
        // 1. All 8 remote endpoints MUST fail closed (400 invalid_request) when session_authority
        //    is omitted (`None`).
        assert_eq!(
            owner
                .triage_started(&TriageStartedRequest {
                    id: item_a,
                    holder: lease_a.holder.clone(),
                    generation: lease_a.generation,
                    session_id: "intake-a".into(),
                    turn_id: "t-a-1".into(),
                    session_authority: None,
                })
                .unwrap_err()
                .code(),
            "invalid_request"
        );
        assert_eq!(
            owner
                .started_triages(&StartedTriageQuery {
                    limit: 8,
                    session_authority: None,
                })
                .unwrap_err()
                .code(),
            "invalid_request"
        );
        assert_eq!(
            owner
                .triage_turn_ended(&TriageTurnEndedRequest {
                    id: item_a,
                    generation: 1,
                    turn_id: "t-a-1".into(),
                    ending: IntakeTurnEnding::Failed,
                    detail: "missing auth".into(),
                    session_authority: None,
                })
                .unwrap_err()
                .code(),
            "invalid_request"
        );
        assert_eq!(
            owner
                .adjudication_started(&AdjudicationStartedRequest {
                    key: batch_a.key.clone(),
                    holder: batch_a.holder.clone(),
                    session_id: "intake-a".into(),
                    turn_id: "adj-a-1".into(),
                    session_authority: None,
                })
                .unwrap_err()
                .code(),
            "invalid_request"
        );
        assert_eq!(
            owner
                .started_adjudications(&StartedTriageQuery {
                    limit: 8,
                    session_authority: None,
                })
                .unwrap_err()
                .code(),
            "invalid_request"
        );
        assert_eq!(
            owner
                .adjudication_turn_ended(&AdjudicationTurnEndedRequest {
                    key: batch_a.key.clone(),
                    turn_id: "adj-a-1".into(),
                    ending: IntakeTurnEnding::Failed,
                    tokens: None,
                    detail: Some("missing auth".into()),
                    session_authority: None,
                })
                .unwrap_err()
                .code(),
            "invalid_request"
        );
        assert_eq!(
            owner
                .pending_notices(&NoticeQuery {
                    limit: 8,
                    session_authority: None,
                })
                .unwrap_err()
                .code(),
            "invalid_request"
        );
        assert_eq!(
            owner
                .notices_shown(&NoticesShownRequest {
                    reports: vec![report_a],
                    session_authority: None,
                })
                .unwrap_err()
                .code(),
            "invalid_request"
        );

        // 2. Owner A starts triage & adjudication with auth_a.
        owner
            .triage_started(&TriageStartedRequest {
                id: item_a,
                holder: lease_a.holder,
                generation: lease_a.generation,
                session_id: "intake-a".into(),
                turn_id: "t-a-1".into(),
                session_authority: auth_a.clone(),
            })
            .unwrap();
        owner
            .adjudication_started(&AdjudicationStartedRequest {
                key: batch_a.key.clone(),
                holder: batch_a.holder,
                session_id: "intake-a".into(),
                turn_id: "adj-a-1".into(),
                session_authority: auth_a.clone(),
            })
            .unwrap();

        // 3. Owner B (auth_b) sees NONE of Owner A's or legacy-NULL rows and gets 403 Forbidden
        //    on every cross-authority or legacy-NULL mutation.
        assert!(
            owner
                .started_triages(&StartedTriageQuery {
                    limit: 8,
                    session_authority: auth_b.clone(),
                })
                .unwrap()
                .is_empty()
        );
        assert!(
            owner
                .started_adjudications(&StartedTriageQuery {
                    limit: 8,
                    session_authority: auth_b.clone(),
                })
                .unwrap()
                .is_empty()
        );
        assert!(
            owner
                .pending_notices(&NoticeQuery {
                    limit: 8,
                    session_authority: auth_b.clone(),
                })
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            owner
                .triage_turn_ended(&TriageTurnEndedRequest {
                    id: item_a,
                    generation: 1,
                    turn_id: "t-a-1".into(),
                    ending: IntakeTurnEnding::Failed,
                    detail: "foreign".into(),
                    session_authority: auth_b.clone(),
                })
                .unwrap_err()
                .code(),
            "forbidden"
        );
        assert_eq!(
            owner
                .triage_turn_ended(&TriageTurnEndedRequest {
                    id: legacy_item,
                    generation: 1,
                    turn_id: "legacy-t-1".into(),
                    ending: IntakeTurnEnding::Failed,
                    detail: "legacy".into(),
                    session_authority: auth_a.clone(),
                })
                .unwrap_err()
                .code(),
            "forbidden"
        );
        assert_eq!(
            owner
                .adjudication_turn_ended(&AdjudicationTurnEndedRequest {
                    key: batch_a.key.clone(),
                    turn_id: "adj-a-1".into(),
                    ending: IntakeTurnEnding::Failed,
                    tokens: Some(10),
                    detail: Some("foreign".into()),
                    session_authority: auth_b.clone(),
                })
                .unwrap_err()
                .code(),
            "forbidden"
        );
        assert_eq!(
            owner
                .notices_shown(&NoticesShownRequest {
                    reports: vec![report_a],
                    session_authority: auth_b,
                })
                .unwrap_err()
                .code(),
            "forbidden"
        );
        assert_eq!(
            owner
                .notices_shown(&NoticesShownRequest {
                    reports: vec![legacy_report],
                    session_authority: auth_a.clone(),
                })
                .unwrap_err()
                .code(),
            "forbidden"
        );

        // 4. Owner A (auth_a) sees ONLY its own rows (not legacy-NULL) and succeeds on all
        //    authoritative mutations.
        let triages_a = owner
            .started_triages(&StartedTriageQuery {
                limit: 8,
                session_authority: auth_a.clone(),
            })
            .unwrap();
        assert_eq!(triages_a.len(), 1);
        assert_eq!(triages_a[0].id, item_a);
        assert_eq!(triages_a[0].session_authority, auth_a);

        let batches_a = owner
            .started_adjudications(&StartedTriageQuery {
                limit: 8,
                session_authority: auth_a.clone(),
            })
            .unwrap();
        assert_eq!(batches_a.len(), 1);
        assert_eq!(batches_a[0].key, batch_a.key);

        let notices_a = owner
            .pending_notices(&NoticeQuery {
                limit: 8,
                session_authority: auth_a.clone(),
            })
            .unwrap();
        assert_eq!(notices_a.len(), 1);
        assert_eq!(notices_a[0].report, report_a);

        owner
            .triage_turn_ended(&TriageTurnEndedRequest {
                id: item_a,
                generation: 1,
                turn_id: "t-a-1".into(),
                ending: IntakeTurnEnding::Failed,
                detail: "owner a retry".into(),
                session_authority: auth_a.clone(),
            })
            .unwrap();
        owner
            .adjudication_turn_ended(&AdjudicationTurnEndedRequest {
                key: batch_a.key,
                turn_id: "adj-a-1".into(),
                ending: IntakeTurnEnding::Failed,
                tokens: Some(12),
                detail: Some("owner a retry".into()),
                session_authority: auth_a.clone(),
            })
            .unwrap();
        owner
            .notices_shown(&NoticesShownRequest {
                reports: vec![report_a],
                session_authority: auth_a.clone(),
            })
            .unwrap();
        assert!(
            owner
                .pending_notices(&NoticeQuery {
                    limit: 8,
                    session_authority: auth_a,
                })
                .unwrap()
                .is_empty()
        );
    })
    .await
    .unwrap();

    server.abort();
}
