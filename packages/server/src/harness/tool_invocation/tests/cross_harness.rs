//! Cross-harness managed-tool bridge integration tests exercising the three real bundled
//! harness plugins (`bcode.claude-code`, `bcode.codex-harness`, `bcode.antigravity-harness`)
//! alongside bundled Bcode tools (`bcode.ocr`, `bcode.harness`, `bcode.filesystem`,
//! `bcode.shell`, `bcode.web-search`, `bcode.question`, `bcode.default-agents`).

use super::*;
use crate::harness::native_policy::decide_page;
use bcode_config::{HarnessToolExposureOverride, ManagedToolExposureMode};
use bcode_harness_models::{
    HARNESS_SCHEMA_VERSION, HarnessAuthBinding, HarnessAuthCustody, HarnessCapabilities,
    HarnessCapability, HarnessCompleteness, HarnessInstance, HarnessInteraction,
    HarnessInteractionKind, HarnessObservation, HarnessObservationKind, HarnessRequest,
    HarnessRequestKind, HarnessSupportLevel,
};
use bcode_session_models::external_harness::{HostApprovalAuthority, HostApprovalDecision};
use std::sync::atomic::{AtomicBool, Ordering};

const CLAUDE_PLUGIN_ID: &str = "bcode.claude-code";
const CODEX_PLUGIN_ID: &str = "bcode.codex-harness";
const ANTIGRAVITY_PLUGIN_ID: &str = "bcode.antigravity-harness";
const ALL_HARNESS_PLUGIN_IDS: [&str; 3] =
    [CLAUDE_PLUGIN_ID, CODEX_PLUGIN_ID, ANTIGRAVITY_PLUGIN_ID];

fn harness_capabilities() -> HarnessCapabilities {
    let supported = HarnessCapability {
        support: HarnessSupportLevel::Supported,
        constraints: Vec::new(),
    };
    HarnessCapabilities {
        model_switch: HarnessCapability::unsupported(),
        permission_mode: HarnessCapability::unsupported(),
        resume: supported.clone(),
        steering: supported.clone(),
        approval: supported.clone(),
        questions: supported.clone(),
        assistance: supported.clone(),
        interrupt: supported.clone(),
        authoritative_settlement: supported.clone(),
        background_continuation: supported.clone(),
        authentication: supported,
    }
}

fn harness_instance(instance_id: &str, plugin_id: &str) -> HarnessInstance {
    let provider_id = match plugin_id {
        CLAUDE_PLUGIN_ID => "claude-code",
        CODEX_PLUGIN_ID => "bcode.codex",
        ANTIGRAVITY_PLUGIN_ID => "bcode.antigravity",
        other => other,
    };
    HarnessInstance {
        instance_id: instance_id.to_owned(),
        plugin_id: plugin_id.to_owned(),
        executable: "/not-run".to_owned(),
        config_namespace: format!("/fixture/{instance_id}"),
        auth: HarnessAuthBinding {
            provider_id: provider_id.to_owned(),
            profile: "native".to_owned(),
            credential_namespace: format!("/fixture/{instance_id}"),
            custody: HarnessAuthCustody::NativeManaged,
        },
    }
}

fn bundled_cross_harness_server(
    sessions: bcode_session::SessionManager,
    disabled_plugins: &[&str],
) -> Arc<ServerState> {
    let selection = bcode_plugin::PluginSelection {
        mode: bcode_plugin::PluginSelectionMode::All,
        enabled: BTreeSet::new(),
        disabled: disabled_plugins.iter().map(|id| (*id).to_owned()).collect(),
    };
    let bundles = bcode_bundled_plugins::static_bundled_plugins();
    let mut state = Arc::new(crate::tests::test_server_state_with_plugins(
        sessions,
        crate::tests::load_test_plugins(&selection, &bundles).expect("bundled plugins load"),
    ));
    {
        let host = Arc::get_mut(&mut state).expect("unique server state during setup");
        host.daemon_status.instance_id = "cross-harness-daemon".into();
        host.daemon_status.build_fingerprint = "cross-harness-fixture".into();
        host.daemon_status.artifact_id = Some(bcode_ipc::ArtifactId::current());
    }
    state
}

async fn configure_harness_session(
    state: &Arc<ServerState>,
    working_directory: &Path,
    instance_id: &str,
    plugin_id: &str,
) -> (SessionId, ManagedCaller, ManagedSessionCall) {
    let session = state
        .sessions
        .create_session(None, working_directory.to_path_buf())
        .await
        .expect("create session");
    let durable = ExternalHarnessOwner {
        session_id: session.id,
        generation: 1,
        artifact_id: state.daemon_status.build_fingerprint.clone(),
        daemon_id: state.daemon_status.instance_id.clone(),
    };
    let instance = harness_instance(instance_id, plugin_id);
    state
        .sessions
        .configure_external_harness(&durable, instance.clone(), harness_capabilities())
        .await
        .expect("configure external harness");
    let client = ClientId::new();
    state
        .set_client_runtime_context(
            client,
            Some(ClientRuntimeContext {
                working_directory: Some(working_directory.to_path_buf()),
                ..Default::default()
            }),
        )
        .await;
    let call = ManagedSessionCall {
        session_id: Some(session.id.into()),
        parent_session_id: None,
        assistance_destination_session_id: None,
        harness: HarnessRequest {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: format!("bootstrap-{instance_id}"),
            instance,
            kind: HarnessRequestKind::Inspect,
        },
    };
    (session.id, ManagedCaller::Client(client), call)
}

#[tokio::test]
async fn bundled_harness_plugins_declare_tool_queue_and_managed_tools_manifests() {
    let root = tempfile::tempdir().expect("tempdir");
    let sessions = bcode_session::SessionManager::persistent_with_metrics_and_lease_owner(
        root.path(),
        bcode_metrics::MetricsRegistry::disabled(),
        bcode_session::lease::SessionLeaseOwnerContext {
            build_fingerprint: Some("cross-harness-fixture".into()),
            daemon_instance_id: Some("cross-harness-daemon".into()),
            ..Default::default()
        },
    )
    .expect("session manager");
    let manifests = {
        let state = bundled_cross_harness_server(sessions, &[]);
        state.plugins.registry().manifests().clone()
    };

    for plugin_id in ALL_HARNESS_PLUGIN_IDS {
        let manifest = manifests
            .get(plugin_id)
            .unwrap_or_else(|| panic!("expected manifest for {plugin_id}"));
        assert!(
            manifest.services.iter().any(|service| service.interface_id
                == bcode_harness_models::tool_queue_contract::INTERFACE_ID_STR),
            "{plugin_id} must declare {}",
            bcode_harness_models::tool_queue_contract::INTERFACE_ID_STR
        );
        assert_ne!(
            manifest.managed_tools.covered_tools,
            Vec::<String>::new(),
            "{plugin_id} must declare covered_tools"
        );
        assert!(
            manifest
                .managed_tools
                .covered_tools
                .iter()
                .any(|tool| tool == "shell.run")
        );
        assert!(
            !manifest
                .managed_tools
                .covered_tools
                .iter()
                .any(|tool| tool == "ocr.extract")
        );
        assert!(
            !manifest
                .managed_tools
                .covered_tools
                .iter()
                .any(|tool| tool == "harness.delegate")
        );
    }

    assert_eq!(
        manifests[CLAUDE_PLUGIN_ID]
            .managed_tools
            .bridge_tool_prefix
            .as_deref(),
        Some("mcp__bcode-tools__")
    );
    assert_eq!(
        manifests[ANTIGRAVITY_PLUGIN_ID]
            .managed_tools
            .bridge_tool_prefix
            .as_deref(),
        Some("mcp__bcode-tools__")
    );
    assert_eq!(
        manifests[CODEX_PLUGIN_ID].managed_tools.bridge_tool_prefix,
        None
    );
}

async fn assert_complement_and_all_modes(
    state: &Arc<ServerState>,
    session: SessionId,
    caller: &ManagedCaller,
    call: &ManagedSessionCall,
    bridge: &mut ManagedToolBridge,
    plugin_id: &str,
    covers_filesystem_read: bool,
) {
    // 1. Default Complement: omits each harness's covered_tools and exposes Bcode-unique tools.
    let catalog = catalog_tool_names(bridge).await;
    let ads = build_bridged_tool_advertisements(state, caller, call).await;
    let ad_names: BTreeSet<String> = ads.iter().map(|ad| ad.canonical_name.clone()).collect();
    assert_eq!(
        catalog, ad_names,
        "{plugin_id}: catalog and pre-open advertisements must agree under Complement"
    );
    assert!(
        catalog.contains("ocr.extract") && catalog.contains("harness.delegate"),
        "{plugin_id}: Complement must expose Bcode-unique tools"
    );
    assert!(
        !catalog.contains("shell.run") && !catalog.contains("filesystem.write"),
        "{plugin_id}: Complement must omit covered shell.run and filesystem.write"
    );
    assert_eq!(
        catalog.contains("filesystem.read"),
        !covers_filesystem_read,
        "{plugin_id}: filesystem.read exposure under Complement must match manifest covered_tools"
    );

    // 2. Mode = All: exposes covered tools alongside Bcode-unique tools.
    let mut all_cfg = bcode_config::BcodeConfig::default();
    all_cfg.harness.tools.mode = ManagedToolExposureMode::All;
    state.session_configs.lock().await.insert(session, all_cfg);
    let all_names = catalog_tool_names(bridge).await;
    for expected in [
        "shell.run",
        "filesystem.read",
        "filesystem.write",
        "ocr.extract",
        "harness.delegate",
    ] {
        assert!(
            all_names.contains(expected),
            "{plugin_id}: All exposes {expected}"
        );
    }
}

async fn assert_none_and_instance_override_modes(
    state: &Arc<ServerState>,
    session: SessionId,
    caller: &ManagedCaller,
    call: &ManagedSessionCall,
    bridge: &mut ManagedToolBridge,
    instance_id: &str,
    plugin_id: &str,
) {
    // 3. Mode = None: exposes no tools at all.
    let mut none_cfg = bcode_config::BcodeConfig::default();
    none_cfg.harness.tools.mode = ManagedToolExposureMode::None;
    state.session_configs.lock().await.insert(session, none_cfg);
    assert_eq!(
        catalog_tool_names(bridge).await,
        BTreeSet::new(),
        "{plugin_id}: None must hide every tool from catalog"
    );
    assert_eq!(
        build_bridged_tool_advertisements(state, caller, call).await,
        Vec::new(),
        "{plugin_id}: None must hide every tool from advertisements"
    );

    // 4. Per-instance override + include/exclude under Complement:
    //    Global mode is None, but this instance overrides to Complement, explicitly includes
    //    covered `shell.run`, and explicitly excludes Bcode-unique `ocr.extract`.
    let mut override_cfg = bcode_config::BcodeConfig::default();
    override_cfg.harness.tools.mode = ManagedToolExposureMode::None;
    override_cfg.harness.tools.instances.insert(
        instance_id.to_owned(),
        HarnessToolExposureOverride {
            mode: Some(ManagedToolExposureMode::Complement),
            include: BTreeSet::from(["shell.run".to_owned()]),
            exclude: BTreeSet::from(["ocr.extract".to_owned()]),
        },
    );
    state
        .session_configs
        .lock()
        .await
        .insert(session, override_cfg);
    let override_names = catalog_tool_names(bridge).await;
    assert!(
        override_names.contains("shell.run"),
        "{plugin_id}: instance include must re-expose covered shell.run"
    );
    assert!(
        !override_names.contains("ocr.extract"),
        "{plugin_id}: instance exclude must hide ocr.extract"
    );
    assert!(
        override_names.contains("harness.delegate"),
        "{plugin_id}: instance Complement keeps harness.delegate"
    );
    assert!(
        !override_names.contains("filesystem.write"),
        "{plugin_id}: instance Complement still omits covered filesystem.write"
    );
}

#[tokio::test]
async fn cross_harness_exposure_filtering_modes_and_instance_overrides() {
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::write(root.path().join("sample.txt"), "hello").expect("write sample");
    let sessions = bcode_session::SessionManager::persistent_with_metrics_and_lease_owner(
        root.path(),
        bcode_metrics::MetricsRegistry::disabled(),
        bcode_session::lease::SessionLeaseOwnerContext {
            build_fingerprint: Some("cross-harness-fixture".into()),
            daemon_instance_id: Some("cross-harness-daemon".into()),
            ..Default::default()
        },
    )
    .expect("session manager");
    let state = bundled_cross_harness_server(sessions, &[]);
    crate::harness::install_canonical_backend(&state).expect("install canonical backend");

    for (instance_id, plugin_id, covers_filesystem_read) in [
        ("claude-main", CLAUDE_PLUGIN_ID, true),
        ("codex-main", CODEX_PLUGIN_ID, false),
        ("antigravity-main", ANTIGRAVITY_PLUGIN_ID, true),
    ] {
        let (session, caller, call) =
            configure_harness_session(&state, root.path(), instance_id, plugin_id).await;
        let (_endpoint, mut bridge) = ManagedToolBridge::issue(
            Arc::clone(&state),
            caller.clone(),
            clone_call(&call),
            TurnExecutionOptions::default(),
            Arc::new(TurnCancelState::default()),
        )
        .await
        .expect("issue managed tool bridge");
        Box::pin(assert_complement_and_all_modes(
            &state,
            session,
            &caller,
            &call,
            &mut bridge,
            plugin_id,
            covers_filesystem_read,
        ))
        .await;
        Box::pin(assert_none_and_instance_override_modes(
            &state,
            session,
            &caller,
            &call,
            &mut bridge,
            instance_id,
            plugin_id,
        ))
        .await;
    }
    drop(state);
}

struct LiveQueueStub {
    live: Arc<AtomicBool>,
}

impl crate::harness_dispatch::ManagedSessionBackend for LiveQueueStub {
    fn shutdown(&self) -> crate::harness_dispatch::ManagedSessionTask<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn execute<'a>(
        &'a self,
        _caller: &'a crate::harness_dispatch::ManagedCaller,
        _call: bcode_plugin_sdk::managed_session::ManagedSessionCall,
    ) -> crate::harness_dispatch::ManagedSessionTask<'a, bcode_harness_models::HarnessServiceResponse>
    {
        Box::pin(async { Err(crate::harness::ManagedHarnessError::Unsupported) })
    }

    fn auth_scope<'a>(
        &'a self,
        _caller: &'a crate::harness_dispatch::ManagedCaller,
        _session_id: SessionId,
        _instance_id: &'a str,
    ) -> crate::harness_dispatch::ManagedSessionTask<
        'a,
        crate::harness_dispatch::ManagedAuthAdmission,
    > {
        Box::pin(async { Err(crate::harness::ManagedHarnessError::Unsupported) })
    }

    fn has_live_tool_queue(&self, _session_id: SessionId) -> bool {
        self.live.load(Ordering::SeqCst)
    }
}

#[tokio::test]
async fn single_hop_auto_approval_matches_claude_and_antigravity_manifests_only_when_queue_live() {
    let root = tempfile::tempdir().expect("tempdir");
    let sessions = bcode_session::SessionManager::persistent(root.path()).expect("session manager");
    let session = sessions
        .create_session(None, root.path().to_path_buf())
        .await
        .expect("create session");
    let state = bundled_cross_harness_server(sessions, &[]);
    let queue_live = Arc::new(AtomicBool::new(false));
    assert!(
        state
            .managed_sessions
            .set(Arc::new(LiveQueueStub {
                live: Arc::clone(&queue_live),
            }))
            .is_ok()
    );

    let observations = vec![HarnessObservation {
        observation_id: "obs-ocr-approval".into(),
        session_id: session.id.to_string(),
        generation: 1,
        native_correlations: Vec::new(),
        completeness: HarnessCompleteness::Complete,
        kind: HarnessObservationKind::Interaction {
            interaction: HarnessInteraction {
                request_id: "req-ocr".into(),
                session_id: session.id.to_string(),
                generation: 1,
                kind: HarnessInteractionKind::Approval,
                prompt: "Allow bridged OCR tool?".into(),
                scope: String::new(),
                choices: Vec::new(),
                tool_name: Some("mcp__bcode-tools__ocr_extract".into()),
                input_preview: Some("{}".into()),
            },
        },
    }];

    // Unbound: every harness plugin leaves the approval for the user.
    for plugin_id in ALL_HARNESS_PLUGIN_IDS {
        let unbound = decide_page(&state, session.id, plugin_id, &observations, &[]).await;
        assert_eq!(
            unbound,
            Vec::new(),
            "{plugin_id}: unbound queue must prompt the user"
        );
    }

    // Bound: Claude Code and Antigravity auto-approve single-hop; Codex has no MCP prefix so it
    // does not auto-approve an MCP-prefixed native approval.
    queue_live.store(true, Ordering::SeqCst);
    for plugin_id in [CLAUDE_PLUGIN_ID, ANTIGRAVITY_PLUGIN_ID] {
        let bound = decide_page(&state, session.id, plugin_id, &observations, &[]).await;
        assert_eq!(
            bound,
            vec![HostApprovalDecision {
                request_id: "req-ocr".into(),
                approved: true,
                decided_by: HostApprovalAuthority::AgentPolicy,
                reason: Some("Delegated to Bcode host tool bridge".into()),
            }],
            "{plugin_id}: bound queue must auto-approve mcp__bcode-tools__ocr_extract"
        );
    }
    let codex_bound = decide_page(&state, session.id, CODEX_PLUGIN_ID, &observations, &[]).await;
    drop(state);
    assert_eq!(
        codex_bound,
        Vec::new(),
        "Codex declares bridge_tool_prefix = None and must not auto-approve MCP-prefixed requests"
    );
}

#[tokio::test]
async fn disabling_one_harness_plugin_preserves_tool_bridging_on_other_harnesses() {
    for disabled_plugin in ALL_HARNESS_PLUGIN_IDS {
        let root = tempfile::tempdir().expect("tempdir");
        let sessions = bcode_session::SessionManager::persistent_with_metrics_and_lease_owner(
            root.path(),
            bcode_metrics::MetricsRegistry::disabled(),
            bcode_session::lease::SessionLeaseOwnerContext {
                build_fingerprint: Some("cross-harness-fixture".into()),
                daemon_instance_id: Some("cross-harness-daemon".into()),
                ..Default::default()
            },
        )
        .expect("session manager");
        let state = bundled_cross_harness_server(sessions, &[disabled_plugin]);
        crate::harness::install_canonical_backend(&state).expect("install canonical backend");

        assert!(
            !state
                .plugins
                .registry()
                .manifests()
                .contains_key(disabled_plugin),
            "{disabled_plugin} must not be loaded when disabled"
        );

        for active_plugin in ALL_HARNESS_PLUGIN_IDS
            .into_iter()
            .filter(|id| *id != disabled_plugin)
        {
            let instance_id = format!("active-{active_plugin}");
            let (_session, caller, call) =
                configure_harness_session(&state, root.path(), &instance_id, active_plugin).await;
            let (_endpoint, mut bridge) = ManagedToolBridge::issue(
                Arc::clone(&state),
                caller.clone(),
                clone_call(&call),
                TurnExecutionOptions::default(),
                Arc::new(TurnCancelState::default()),
            )
            .await
            .unwrap_or_else(|err| {
                panic!(
                    "expected {active_plugin} bridge to work while {disabled_plugin} is disabled: {err}"
                )
            });

            let catalog = catalog_tool_names(&mut bridge).await;
            let ads = build_bridged_tool_advertisements(&state, &caller, &call).await;
            assert!(
                catalog.contains("ocr.extract") && catalog.contains("harness.delegate"),
                "{active_plugin} must still expose Bcode-unique tools while {disabled_plugin} is disabled"
            );
            assert!(
                !catalog.contains("shell.run"),
                "{active_plugin} must still apply Complement filtering while {disabled_plugin} is disabled"
            );
            assert!(
                ads.iter().any(|ad| ad.canonical_name == "ocr.extract"),
                "{active_plugin} must still advertise ocr.extract while {disabled_plugin} is disabled"
            );
        }
        drop(state);
    }
}
