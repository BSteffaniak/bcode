//! Cross-harness managed-tool bridge integration tests exercising the real bundled
//! harness plugins (`bcode.claude-code`, `bcode.codex-harness`, `bcode.antigravity-harness`,
//! `bcode.opencode-harness`) alongside bundled Bcode tools (`bcode.ocr`, `bcode.harness`, `bcode.filesystem`,
//! `bcode.shell`, `bcode.web-search`, `bcode.question`, `bcode.default-agents`).

use super::*;
use crate::harness::native_policy::decide_page;
use bcode_config::{HarnessToolExposureOverride, ManagedToolExposureMode};
use bcode_harness_models::{
    HARNESS_SCHEMA_VERSION, HarnessAuthBinding, HarnessAuthCustody, HarnessCapabilities,
    HarnessCapability, HarnessCompleteness, HarnessInstance, HarnessInteraction,
    HarnessInteractionKind, HarnessNativeCall, HarnessNativeVerdictKind, HarnessObservation,
    HarnessObservationKind, HarnessRequest, HarnessRequestKind, HarnessSupportLevel,
};
use bcode_session_models::external_harness::{HostApprovalAuthority, HostApprovalDecision};
use std::sync::atomic::{AtomicBool, Ordering};

const CLAUDE_PLUGIN_ID: &str = "bcode.claude-code";
const CODEX_PLUGIN_ID: &str = "bcode.codex-harness";
const ANTIGRAVITY_PLUGIN_ID: &str = "bcode.antigravity-harness";
const OPENCODE_PLUGIN_ID: &str = "bcode.opencode-harness";
const ALL_HARNESS_PLUGIN_IDS: [&str; 4] = [
    CLAUDE_PLUGIN_ID,
    CODEX_PLUGIN_ID,
    ANTIGRAVITY_PLUGIN_ID,
    OPENCODE_PLUGIN_ID,
];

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
        OPENCODE_PLUGIN_ID => "bcode.opencode",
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
        crate::tests::publish_test_execution_lifetime(host);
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
        manifests[OPENCODE_PLUGIN_ID]
            .managed_tools
            .bridge_tool_prefix
            .as_deref(),
        Some("bcode-tools_")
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
    // Antigravity cannot ask the user by itself, so it needs Bcode's tool.
    assert_eq!(
        catalog.contains("question"),
        ![CLAUDE_PLUGIN_ID, OPENCODE_PLUGIN_ID].contains(&plugin_id),
        "{plugin_id}: only Claude Code and OpenCode replace Bcode's question tool with their own"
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
        ("opencode-main", OPENCODE_PLUGIN_ID, true),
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

/// The effective configuration of a `build` agent that denies rebases, with a layer over it that
/// allows everything and one that denies merges.
fn layered_command_config() -> bcode_config::BcodeConfig {
    toml::from_str(
        r#"
[agent.build.tools]
"shell.run" = true

[agent.build.permission.command_patterns]
"git <options>* rebase ..." = "deny"

[agent.build.permission.command_policy]
version = 1

[[agent.build.permission.command_policy.layers]]
command = { "*" = "allow" }

[[agent.build.permission.command_policy.layers]]
command_patterns = { "git <options>* merge ..." = "deny" }
"#,
    )
    .expect("layered command configuration")
}

/// Whether the host approves Claude Code's `Bash` approval for `command`, and why not.
async fn decide_bash(
    state: &Arc<ServerState>,
    session: SessionId,
    command: &str,
) -> (bool, Option<String>) {
    let observations = [HarnessObservation {
        observation_id: "obs-bash".into(),
        session_id: session.to_string(),
        generation: 1,
        native_correlations: Vec::new(),
        completeness: HarnessCompleteness::Complete,
        kind: HarnessObservationKind::Interaction {
            interaction: HarnessInteraction {
                request_id: "req-bash".into(),
                session_id: session.to_string(),
                generation: 1,
                kind: HarnessInteractionKind::Approval,
                prompt: "Allow Bash?".into(),
                scope: String::new(),
                choices: Vec::new(),
                tool_name: Some("Bash".into()),
                input_preview: Some(serde_json::json!({ "command": command }).to_string()),
            },
        },
    }];
    let mut decisions = decide_page(state, session, CLAUDE_PLUGIN_ID, &observations, &[]).await;
    assert_eq!(decisions.len(), 1, "{command}: {decisions:?}");
    let decision = decisions.remove(0);
    assert_eq!(decision.decided_by, HostApprovalAuthority::AgentPolicy);
    (decision.approved, decision.reason)
}

#[tokio::test]
async fn native_bash_approvals_follow_command_layers_behind_an_assignment() {
    for stored in [false, true] {
        let root = tempfile::tempdir().expect("tempdir");
        let sessions =
            bcode_session::SessionManager::persistent(root.path()).expect("session manager");
        let session = sessions
            .create_session(None, root.path().to_path_buf())
            .await
            .expect("create session")
            .id;
        let mut state = bundled_cross_harness_server(sessions, &[]);
        if stored {
            state
                .session_configs
                .lock()
                .await
                .insert(session, layered_command_config());
        } else {
            Arc::get_mut(&mut state)
                .expect("unique server state during setup")
                .startup_config = layered_command_config();
        }
        for command in [
            "git rebase --continue",
            "GIT_EDITOR=true git rebase --continue",
            "git rebase origin/master; GIT_EDITOR=true git rebase --continue",
        ] {
            assert_eq!(
                decide_bash(&state, session, command).await,
                (true, None),
                "{command}, stored: {stored}"
            );
        }
        let (approved, reason) =
            decide_bash(&state, session, "GIT_EDITOR=true git merge topic").await;
        assert!(!approved, "stored: {stored}");
        let reason = reason.expect("a denial says why");
        assert!(reason.contains("command policy layer 2"), "{reason}");
        drop(state);
    }
}

/// What a parent may approve for its child: only what its own rules and turn allow for certain.
#[tokio::test]
async fn rules_allow_the_call_of_another_session_only_for_certain() {
    let root = tempfile::tempdir().expect("tempdir");
    let sessions = bcode_session::SessionManager::persistent(root.path()).expect("session manager");
    let parent = sessions
        .create_session(None, root.path().to_path_buf())
        .await
        .expect("create session")
        .id;
    let mut state = bundled_cross_harness_server(sessions, &[]);
    Arc::get_mut(&mut state)
        .expect("unique server state during setup")
        .startup_config = toml::from_str(
        "[agent.build.permission]\ncommand = { \"*\" = \"ask\", \"make *\" = \"allow\", \
         \"halt *\" = \"deny\" }\n",
    )
    .expect("command rules");
    let child = bcode_session_models::SessionChildCreateRequest {
        child_id: SessionId::new(),
        parent_id: parent,
        name: None,
        working_directory: root.path().to_path_buf(),
    };
    let child = Box::pin(state.sessions.create_child_session(child))
        .await
        .expect("create child")
        .id;
    let whole = |command: &str| Some(serde_json::json!({ "command": command }).to_string());
    let turn = TurnExecutionOptions::default;
    let only = |tool: &str| TurnExecutionOptions {
        tool_allowlist: Some(vec![tool.into()]),
        ..TurnExecutionOptions::default()
    };
    for (tool, input, execution, allowed) in [
        ("Bash", whole("make all"), turn(), true),
        ("Bash", whole("curl example.com"), turn(), false),
        ("Bash", whole("halt now"), turn(), false),
        // A shortened preview and a tool that no rule covers cannot be judged.
        ("Bash", Some(r#"{"command": "make a"#.into()), turn(), false),
        ("Unheard", whole("make all"), turn(), false),
        ("Bash", whole("make all"), only("shell.run"), true),
        ("Bash", whole("make all"), only("filesystem.read"), false),
        (
            "Bash",
            whole("make all"),
            TurnExecutionOptions {
                permission_mode: bcode_session_models::TurnPermissionMode::AlwaysAsk,
                ..turn()
            },
            false,
        ),
        (
            "Bash",
            whole("make all"),
            TurnExecutionOptions {
                agent_profile: Some("plan".into()),
                ..turn()
            },
            false,
        ),
    ] {
        let turn = crate::delegated_prompts::TurnAuthority {
            session: parent,
            execution,
            bypasses: false,
        };
        let request = HarnessInteraction {
            request_id: "req".into(),
            session_id: SessionId::new().to_string(),
            generation: 1,
            kind: HarnessInteractionKind::Approval,
            prompt: "Allow it?".into(),
            scope: String::new(),
            choices: Vec::new(),
            tool_name: Some(tool.into()),
            input_preview: input,
        };
        assert_eq!(
            Box::pin(crate::harness::native_policy::parent_may_approve(
                &state,
                (parent, child),
                &turn,
                CLAUDE_PLUGIN_ID,
                &request,
                &request
            ))
            .await,
            allowed,
            "{request:?} {turn:?}"
        );
    }
    drop(state);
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

/// One native approval, as `plugin_id` reports it.
fn native_request(
    session: SessionId,
    request_id: &str,
    kind: HarnessInteractionKind,
    tool: Option<&str>,
    input: &str,
) -> HarnessObservation {
    HarnessObservation {
        observation_id: format!("obs-{request_id}"),
        session_id: session.to_string(),
        generation: 1,
        native_correlations: Vec::new(),
        completeness: HarnessCompleteness::Complete,
        kind: HarnessObservationKind::Interaction {
            interaction: HarnessInteraction {
                request_id: request_id.into(),
                session_id: session.to_string(),
                generation: 1,
                kind,
                prompt: "Allow?".into(),
                scope: String::new(),
                choices: Vec::new(),
                tool_name: tool.map(str::to_owned),
                input_preview: Some(input.into()),
            },
        },
    }
}

/// Rules of `build` that allow, ask and deny; `refuse_instead_of_asking` can follow.
const BUILD_RULES: &str = r#"
[agent.build.permission]
command = { "*" = "allow", "curl *" = "ask", "rm *" = "deny" }
"#;

async fn approvals_fixture() -> (tempfile::TempDir, Arc<ServerState>, SessionId) {
    let root = tempfile::tempdir().expect("tempdir");
    let sessions = bcode_session::SessionManager::persistent(root.path()).expect("session manager");
    let session = sessions
        .create_session(None, root.path().to_path_buf())
        .await
        .expect("create session")
        .id;
    let state = bundled_cross_harness_server(sessions, &[]);
    (root, state, session)
}

async fn configure_rules(state: &ServerState, session: SessionId, rules: &str) {
    let config: bcode_config::BcodeConfig = toml::from_str(rules).expect("rules");
    state.session_configs.lock().await.insert(session, config);
}

/// The reason of a refusal that stands in for a question.
fn unasked_reason(decision: &HostApprovalDecision) -> &str {
    assert!(!decision.approved, "{decision:?}");
    assert_eq!(decision.decided_by, HostApprovalAuthority::AgentPolicy);
    let reason = decision.reason.as_deref().expect("a refusal says why");
    assert!(reason.contains("nobody is there to answer"), "{reason}");
    reason
}

#[tokio::test]
async fn native_requests_that_would_ask_are_refused_when_nobody_attends_the_agent() {
    use HarnessInteractionKind::{Approval, Question};
    let (_root, state, session) = approvals_fixture().await;
    // Codex sends no input that the policy can read; see the test below.
    for (plugin_id, shell) in [
        (CLAUDE_PLUGIN_ID, "Bash"),
        (ANTIGRAVITY_PLUGIN_ID, "run_command"),
        (OPENCODE_PLUGIN_ID, "shell"),
    ] {
        let field = state.plugins.registry().manifests()[plugin_id]
            .native_tools
            .iter()
            .find(|tool| tool.tool_name == shell)
            .expect("declared shell tool")
            .fields[0]
            .clone();
        let run = |id: &str, command: &str| {
            let input = serde_json::json!({ field.as_str(): command }).to_string();
            native_request(session, id, Approval, Some(shell), &input)
        };
        let page = [
            run("allowed", "ls"),
            run("denied", "rm x"),
            run("asks", "curl https://x.test"),
            run("unjudged", "tail --pid=$(pgrep -o -f x) -f log; $TOOL"),
            native_request(
                session,
                "undeclared",
                Approval,
                Some("mcp__other__do"),
                "{}",
            ),
            native_request(session, "unnamed", Approval, None, "{}"),
            native_request(session, "unreadable", Approval, Some(shell), "touch x"),
            native_request(session, "question", Question, None, "{}"),
        ];
        configure_rules(&state, session, BUILD_RULES).await;
        let attended = decide_page(&state, session, plugin_id, &page, &[]).await;
        assert_eq!(
            attended
                .iter()
                .map(|decision| (decision.request_id.as_str(), decision.approved))
                .collect::<Vec<_>>(),
            [("allowed", true), ("denied", false)],
            "{plugin_id}: the user answers everything else"
        );

        let rules = format!("{BUILD_RULES}refuse_instead_of_asking = true\n");
        configure_rules(&state, session, &rules).await;
        let unattended = decide_page(&state, session, plugin_id, &page, &[]).await;
        assert_eq!(&unattended[..2], &attended, "{plugin_id}");
        let refused = &unattended[2..];
        assert_eq!(refused.len(), 5, "{plugin_id}: questions still wait");
        for (decision, (id, says, next)) in refused.iter().zip([
            ("asks", "`curl *`", "Another form"),
            ("unjudged", "known only when it runs", "Another form"),
            ("undeclared", "`mcp__other__do`", "not available to you"),
            ("unnamed", "which tool", "not available to you"),
            ("unreadable", "could not be read", "not available to you"),
        ]) {
            assert_eq!(decision.request_id, id, "{plugin_id}");
            let reason = unasked_reason(decision);
            assert!(
                reason.contains(says) && reason.contains(next),
                "{plugin_id} {id}: {reason}"
            );
        }
    }
    drop(state);
}

/// Codex describes what it wants to do as text, so no rule can judge it: not the ones that allow
/// or deny either.
#[tokio::test]
async fn codex_approvals_are_all_asked_or_all_refused() {
    use HarnessInteractionKind::{Approval, Question};
    let (_root, state, session) = approvals_fixture().await;
    let approval = |id: &str, method: &str, params: serde_json::Value, diff: Option<&str>| {
        let (tool, preview) = bcode_codex_harness_plugin::approval_display(method, &params, diff);
        native_request(
            session,
            id,
            Approval,
            Some(&tool),
            &preview.expect("preview"),
        )
    };
    let run = |id: &str, command: &str| {
        let params = serde_json::json!({ "command": command, "cwd": "/work" });
        approval(id, "item/commandExecution/requestApproval", params, None)
    };
    let page = [
        run("allowed", "ls"),
        run("denied", "rm x"),
        run("asks", "curl https://x.test"),
        approval(
            "patch",
            "item/fileChange/requestApproval",
            serde_json::json!({}),
            Some("src/lib.rs\n+x"),
        ),
        native_request(session, "question", Question, None, "{}"),
    ];
    configure_rules(&state, session, BUILD_RULES).await;
    let attended = decide_page(&state, session, CODEX_PLUGIN_ID, &page, &[]).await;
    assert_eq!(attended, [], "the user answers everything");

    let rules = format!("{BUILD_RULES}refuse_instead_of_asking = true\n");
    configure_rules(&state, session, &rules).await;
    let unattended = decide_page(&state, session, CODEX_PLUGIN_ID, &page, &[]).await;
    assert_eq!(
        unattended
            .iter()
            .map(|decision| decision.request_id.as_str())
            .collect::<Vec<_>>(),
        ["allowed", "denied", "asks", "patch"],
        "questions still wait"
    );
    for decision in &unattended {
        let reason = unasked_reason(decision);
        assert!(
            reason.contains("could not be read") && reason.contains("not available to you"),
            "{reason}"
        );
    }

    // Plan has no tool that changes files, so nobody is asked about a patch there.
    state
        .sessions
        .append_agent_changed(session, "plan".to_owned())
        .await
        .expect("switch to plan");
    configure_rules(&state, session, "").await;
    let on_plan = decide_page(&state, session, CODEX_PLUGIN_ID, &page, &[]).await;
    assert_eq!(
        on_plan
            .iter()
            .map(|decision| (decision.request_id.as_str(), decision.approved))
            .collect::<Vec<_>>(),
        [("patch", false)]
    );
    drop(state);
}

#[tokio::test]
async fn a_session_on_plan_follows_the_setting_of_build() {
    let (_root, state, session) = approvals_fixture().await;
    state
        .sessions
        .append_agent_changed(session, "plan".to_owned())
        .await
        .expect("switch to plan");
    let page = [native_request(
        session,
        "fetch",
        HarnessInteractionKind::Approval,
        Some("WebFetch"),
        r#"{"url":"https://x.test/"}"#,
    )];
    let refusing = format!("{BUILD_RULES}refuse_instead_of_asking = true\n");
    let attended_plan =
        format!("{refusing}[agent.plan.permission]\nrefuse_instead_of_asking = false\n");
    for (rules, refused) in [
        (BUILD_RULES, false),
        (refusing.as_str(), true),
        (attended_plan.as_str(), false),
    ] {
        configure_rules(&state, session, rules).await;
        let decisions = decide_page(&state, session, CLAUDE_PLUGIN_ID, &page, &[]).await;
        assert_eq!(decisions.len(), usize::from(refused), "{rules}");
        for decision in &decisions {
            assert!(unasked_reason(decision).contains("plan agent asks"));
        }
    }
    drop(state);
}

#[tokio::test]
async fn an_approval_is_refused_when_the_agent_of_the_session_cannot_be_read() {
    let (_root, state, _) = approvals_fixture().await;
    let unknown = SessionId::new();
    let page = [native_request(
        unknown,
        "run",
        HarnessInteractionKind::Approval,
        Some("Bash"),
        r#"{"command":"ls"}"#,
    )];
    configure_rules(&state, unknown, BUILD_RULES).await;
    let attended = decide_page(&state, unknown, CLAUDE_PLUGIN_ID, &page, &[]).await;
    assert_eq!(attended, [], "the user answers");

    let rules = format!("{BUILD_RULES}refuse_instead_of_asking = true\n");
    configure_rules(&state, unknown, &rules).await;
    let unattended = decide_page(&state, unknown, CLAUDE_PLUGIN_ID, &page, &[]).await;
    assert_eq!(unattended.len(), 1);
    let reason = unasked_reason(&unattended[0]);
    assert!(reason.contains(crate::POLICY_UNAVAILABLE), "{reason}");
    drop(state);
}

const PERMISSIONS_STATE: &str = "BCODE_PERMISSIONS_STATE";

/// Run `test` again in a process of its own with `marker` set, because the policy reads the state
/// file that the environment names.
fn run_with_own_permissions_state(test: &str, marker: &str) {
    let home = tempfile::tempdir().expect("home");
    let output = std::process::Command::new(std::env::current_exe().expect("executable"))
        .args(["--exact", test, "--nocapture"])
        .env(marker, "1")
        .env("HOME", home.path())
        .env(PERMISSIONS_STATE, home.path().join("permissions.toml"))
        .output()
        .expect("isolated test");
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// What the host says about calls of Claude Code that wait before its own settings apply.
async fn judged(
    state: &Arc<ServerState>,
    session: SessionId,
    calls: &[(&str, serde_json::Value)],
) -> Vec<(HarnessNativeVerdictKind, Option<String>)> {
    let calls: Vec<HarnessNativeCall> = calls
        .iter()
        .enumerate()
        .map(|(index, (tool, input))| HarnessNativeCall {
            call_id: format!("call-{index}"),
            tool_name: (*tool).to_owned(),
            input_json: input.to_string(),
        })
        .collect();
    let verdicts =
        crate::harness::native_policy::judge_calls(state, session, CLAUDE_PLUGIN_ID, &calls).await;
    assert!(
        verdicts
            .iter()
            .map(|verdict| &verdict.call_id)
            .eq(calls.iter().map(|call| &call.call_id))
    );
    verdicts
        .into_iter()
        .map(|verdict| (verdict.decision, verdict.reason))
        .collect()
}

#[tokio::test]
async fn native_calls_that_ask_nobody_still_meet_the_deny_rules() {
    use HarnessNativeVerdictKind::{Ask, Deny, Pass};
    let (_root, state, session) = approvals_fixture().await;
    let rules =
        format!("{BUILD_RULES}write = {{ \"**\" = \"allow\", \"**/secret\" = \"deny\" }}\n");
    let bash = |command: &str| ("Bash", serde_json::json!({ "command": command }));
    let calls = [
        bash("ls"),
        bash("rm x"),
        bash("ls && rm x"),
        bash("curl https://x.test"),
        bash("rm $(cat list"),
        ("Bash", serde_json::json!({})),
        ("Write", serde_json::json!({ "file_path": "secret" })),
        ("Task", serde_json::json!({})),
        ("Monitor", serde_json::json!({ "command": "rm x" })),
        ("Monitor", serde_json::json!({ "command": "ls" })),
    ];
    configure_rules(&state, session, &rules).await;
    let verdicts = judged(&state, session, &calls).await;
    let decisions: Vec<_> = verdicts.iter().map(|(decision, _)| *decision).collect();
    // What a rule asks about or allows is left to Claude Code; what no rule can judge is asked.
    assert_eq!(
        decisions,
        [Pass, Deny, Deny, Pass, Ask, Ask, Deny, Pass, Deny, Pass]
    );
    for (decision, reason) in &verdicts {
        assert_eq!(reason.is_some(), *decision == Deny, "{verdicts:?}");
    }
    assert!(
        verdicts[1]
            .1
            .as_deref()
            .is_some_and(|reason| reason.contains("rm"))
    );

    // Refusing instead of asking makes no question of a rule a denial of the native settings.
    let unattended = format!("{rules}refuse_instead_of_asking = true\n");
    configure_rules(&state, session, &unattended).await;
    let unattended = judged(&state, session, &calls[..4]).await;
    assert_eq!(
        unattended
            .iter()
            .map(|(decision, _)| *decision)
            .collect::<Vec<_>>(),
        [Pass, Deny, Deny, Pass]
    );

    crate::permission_mode::set(
        &state,
        session,
        bcode_session_models::TurnPermissionMode::Bypass,
    )
    .await;
    let bypassed = judged(&state, session, &calls).await;
    assert!(bypassed.iter().all(|(decision, _)| *decision == Pass));
    drop(state);
}

/// The file tools of Claude Code, each for the file `path`.
fn file_changes(path: &str) -> [(&'static str, serde_json::Value); 4] {
    [
        ("Write", serde_json::json!({ "file_path": path })),
        ("Edit", serde_json::json!({ "file_path": path })),
        ("MultiEdit", serde_json::json!({ "file_path": path })),
        ("NotebookEdit", serde_json::json!({ "notebook_path": path })),
    ]
}

#[tokio::test]
async fn native_file_changes_without_a_rule_follow_the_tools_of_the_agent() {
    use HarnessNativeVerdictKind::{Deny, Pass};
    let (_root, state, session) = approvals_fixture().await;
    let changes = file_changes("src/lib.rs");
    let decisions = async |rules: &str, calls: &[(&str, serde_json::Value)]| {
        configure_rules(&state, session, rules).await;
        judged(&state, session, calls)
            .await
            .into_iter()
            .map(|(decision, _)| decision)
            .collect::<Vec<_>>()
    };
    assert_eq!(decisions("", &changes).await, [Pass; 4]);
    let no_edits = "[agent.build.tools]\n\"filesystem.edit\" = false\n";
    assert_eq!(
        decisions(no_edits, &changes).await,
        [Pass, Deny, Deny, Deny]
    );
    let no_writes = "[agent.build.tools]\n\"filesystem.write\" = false\n";
    assert_eq!(
        decisions(no_writes, &changes).await,
        [Deny, Pass, Pass, Pass]
    );
    // A fetch that no `web` rule matches is no denial either.
    let fetch = [("WebFetch", serde_json::json!({ "url": "https://x.test/" }))];
    let other_web = "[agent.build.permission]\nweb = { \"https://y.test/*\" = \"allow\" }\n";
    assert_eq!(decisions(other_web, &fetch).await, [Pass]);

    state
        .sessions
        .append_agent_changed(session, "plan".to_owned())
        .await
        .expect("switch to plan");
    configure_rules(&state, session, "").await;
    for (decision, reason) in judged(&state, session, &changes).await {
        assert_eq!(decision, Deny);
        assert!(reason.is_some_and(|reason| reason.contains("plan agent")));
    }
    drop(state);
}

/// Whether Bcode's `filesystem.grep` and `filesystem.find` are offered beside the searches of Claude
/// Code.
async fn offers_searches(state: &ServerState, session: SessionId) -> [bool; 2] {
    let tools = super::super::resolve_exposed_tools(
        state,
        session,
        CLAUDE_PLUGIN_ID,
        "instance",
        "build",
        &TurnExecutionOptions::default(),
    )
    .await
    .expect("tools");
    ["filesystem.grep", "filesystem.find"]
        .map(|name| tools.iter().any(|tool| tool.definition.name == name))
}

#[tokio::test]
async fn searches_of_bcode_do_not_take_the_place_of_one_that_is_off() {
    let (_root, state, session) = approvals_fixture().await;
    let search = [("Grep", serde_json::json!({ "pattern": "a" }))];
    let secret = "[agent.build.permission]\nread = { \"**/secret\" = \"deny\" }\n";
    for (off, offered) in [("", true), ("\"filesystem.read\" = false", false)] {
        let rules = format!("{secret}[agent.build.tools]\n{off}\n");
        configure_rules(&state, session, &rules).await;
        let verdicts = judged(&state, session, &search).await;
        assert_eq!(verdicts[0].0, HarnessNativeVerdictKind::Deny, "{rules}");
        assert_eq!(offers_searches(&state, session).await, [offered; 2]);
    }
    drop(state);
}

#[tokio::test]
async fn native_tools_are_off_where_the_user_turned_the_tool_of_bcode_off() {
    use HarnessNativeVerdictKind::{Deny, Pass};
    const TEST: &str = "harness::tool_invocation::tests::cross_harness::native_tools_are_off_where_the_user_turned_the_tool_of_bcode_off";
    const MARKER: &str = "BCODE_SERVER_ISOLATED_NATIVE_TOOLS";
    if std::env::var_os(MARKER).is_none() {
        run_with_own_permissions_state(TEST, MARKER);
        return;
    }
    let state_file = std::env::var_os(PERMISSIONS_STATE).expect("state file");
    let (_root, state, session) = approvals_fixture().await;
    let calls = [
        ("Bash", serde_json::json!({ "command": "ls" })),
        ("Monitor", serde_json::json!({ "command": "ls" })),
        ("Read", serde_json::json!({ "file_path": "a" })),
        // Without a path, a search is one of the working directory.
        ("Grep", serde_json::json!({ "pattern": "a" })),
        ("Write", serde_json::json!({ "file_path": "a" })),
        ("Edit", serde_json::json!({ "file_path": "a" })),
        (
            "WebFetch",
            serde_json::json!({ "url": "https://x.test/", "prompt": "a" }),
        ),
        ("WebSearch", serde_json::json!({ "query": "a" })),
        ("TodoWrite", serde_json::json!({ "todos": [] })),
    ];
    let denied = async |remembered: &str, rules: &str| {
        std::fs::write(&state_file, remembered).expect("state");
        configure_rules(&state, session, rules).await;
        judged(&state, session, &calls)
            .await
            .into_iter()
            .zip(&calls)
            .filter_map(|((decision, _), (tool, _))| {
                assert!(matches!(decision, Deny | Pass), "{tool}: {decision:?}");
                (decision == Deny).then_some(*tool)
            })
            .collect::<Vec<_>>()
    };
    let commands = ["Bash", "Monitor"];
    let reads = ["Read", "Grep"];
    let changes = ["Write", "Edit", "WebFetch"];

    // Nothing is off in a default configuration.
    assert_eq!(denied("", "").await, [""; 0]);

    // By category, which only the state file may name.
    for (tools, expected) in [
        ("command = false", &commands[..]),
        ("read = false", &reads),
        ("write = false", &["Write"]),
        ("edit = false", &["Edit"]),
        ("web = false", &["WebFetch"]),
        // Both name the native tool from outside, so the one that turns it off wins.
        ("edit = false\n\"filesystem.edit\" = true", &["Edit"]),
        ("edit = false\nEdit = true", &[]),
        ("edit = true", &[]),
    ] {
        let remembered = format!("[agent.build.tools]\n{tools}\n");
        assert_eq!(denied(&remembered, "").await, expected, "{tools}");
    }

    // By the tool of Bcode, for the agent or for all of them.
    for (tool, expected) in [
        ("shell.run", &commands[..]),
        ("filesystem.read", &reads),
        ("filesystem.write", &["Write"]),
        ("filesystem.edit", &["Edit"]),
        ("web.fetch", &["WebFetch"]),
        ("web.search", &["WebSearch"]),
    ] {
        for rules in [
            format!("[agent.build.tools]\n\"{tool}\" = false\n"),
            format!("[tools]\ndefault = \"all\"\n[agent.build.tools]\n\"{tool}\" = false\n"),
            format!("[tools]\ndisabled = [\"{tool}\"]\n"),
            format!("[tools]\ndefault = \"all\"\ndisabled = [\"{tool}\"]\n"),
        ] {
            assert_eq!(denied("", &rules).await, expected, "{rules}");
        }
    }

    let no_edits = "[agent.build.permission.tools]\n\"filesystem.edit\" = \"deny\"\n";
    assert_eq!(denied("", no_edits).await, ["Edit"]);
    let no_searches = "[agent.build.permission.tools]\n\"web.search\" = \"deny\"\n";
    assert_eq!(denied("", no_searches).await, ["WebSearch"]);

    // `none` chooses among the tools of Bcode. Commands, reads and searches of the native
    // agent stay.
    let none = "[tools]\ndefault = \"none\"\n";
    assert_eq!(denied("", none).await, changes);
    let none_but_edit = format!("{none}enabled = [\"filesystem.edit\"]\n");
    let remembered = "[agent.build.tools]\nedit = true\n";
    assert_eq!(
        denied(remembered, &none_but_edit).await,
        ["Write", "WebFetch"]
    );
    let none_and_no_shell = format!("{none}disabled = [\"shell.run\"]\n");
    assert_eq!(
        denied("", &none_and_no_shell).await,
        [&commands[..], &changes].concat()
    );

    // The built-in plan agent has the shell and reads too.
    state
        .sessions
        .append_agent_changed(session, "plan".to_owned())
        .await
        .expect("switch to plan");
    let on_plan = denied("", "").await;
    assert!(!on_plan.contains(&"Read") && !on_plan.contains(&"Bash"));
    drop(state);
}

#[tokio::test]
async fn an_opencode_edit_needs_both_file_tools_and_meets_the_rules_of_both() {
    const TEST: &str = "harness::tool_invocation::tests::cross_harness::an_opencode_edit_needs_both_file_tools_and_meets_the_rules_of_both";
    const MARKER: &str = "BCODE_SERVER_ISOLATED_OPENCODE_EDIT";
    if std::env::var_os(MARKER).is_none() {
        run_with_own_permissions_state(TEST, MARKER);
        return;
    }
    let state_file = std::env::var_os(PERMISSIONS_STATE).expect("state file");
    let (_root, state, session) = approvals_fixture().await;
    let input = r#"{"path":"src/lib.rs"}"#;
    for (write, edit, tools, approved) in [
        ("allow", "allow", "", true),
        ("allow", "allow", "\"filesystem.edit\" = false", false),
        ("allow", "allow", "\"filesystem.write\" = false", false),
        ("allow", "allow", "edit = false", false),
        ("allow", "allow", "write = false", false),
        // OpenCode's tool has the name that is an alias in Bcode, and `false` for an alias holds.
        (
            "allow",
            "allow",
            "edit = false\n\"filesystem.edit\" = true",
            false,
        ),
        (
            "allow",
            "allow",
            "edit = true\n\"filesystem.edit\" = false",
            false,
        ),
        (
            "allow",
            "allow",
            "edit = true\n\"filesystem.write\" = false",
            false,
        ),
        ("allow", "allow", "edit = true", true),
        ("deny", "allow", "", false),
        ("allow", "deny", "", false),
    ] {
        let rules = format!(
            "[agent.build.permission]\nwrite = {{ \"src/**\" = \"{write}\" }}\n\
             edit = {{ \"src/**\" = \"{edit}\" }}\n"
        );
        // Only this file may name a category.
        let remembered = format!("[agent.build.tools]\n{tools}\n");
        std::fs::write(&state_file, &remembered).expect("state");
        configure_rules(&state, session, &rules).await;
        let approval = HarnessInteractionKind::Approval;
        let page = [native_request(
            session,
            "edit",
            approval,
            Some("edit"),
            input,
        )];
        let decided = decide_page(&state, session, OPENCODE_PLUGIN_ID, &page, &[]).await;
        assert_eq!(decided.len(), 1, "{rules}{remembered}");
        assert_eq!(decided[0].approved, approved, "{rules}{remembered}");

        // "Accept edits" asks for a verdict instead.
        let call = HarnessNativeCall {
            call_id: "edit".to_owned(),
            tool_name: "edit".to_owned(),
            input_json: input.to_owned(),
        };
        let judge = crate::harness::native_policy::judge_calls;
        let verdicts = judge(&state, session, OPENCODE_PLUGIN_ID, &[call]).await;
        let expected = if approved {
            HarnessNativeVerdictKind::Pass
        } else {
            HarnessNativeVerdictKind::Deny
        };
        assert_eq!(verdicts[0].decision, expected, "{rules}{remembered}");
    }
    drop(state);
}

/// What the host says to one request of `OpenCode`: `None` when it is left to the user.
async fn opencode_answer(
    state: &Arc<ServerState>,
    session: SessionId,
    tool: &str,
    input: &serde_json::Value,
) -> Option<bool> {
    let page = [native_request(
        session,
        "request",
        HarnessInteractionKind::Approval,
        Some(tool),
        &input.to_string(),
    )];
    let decided = decide_page(state, session, OPENCODE_PLUGIN_ID, &page, &[]).await;
    decided.first().map(|decision| decision.approved)
}

#[tokio::test]
async fn an_opencode_edit_is_allowed_only_where_both_tables_allow_every_file() {
    let (_root, state, session) = approvals_fixture().await;
    let one = serde_json::json!({ "path": "src/a" });
    let two = serde_json::json!({ "paths": ["src/a", "src/b"] });
    let secret = serde_json::json!({ "paths": ["src/a", "src/secret"] });
    let unreadable = serde_json::json!({ "paths": ["src/a", 1] });
    let everything = "\"**\" = \"allow\"";
    let but_secret = format!("{everything}, \"**/secret\" = \"deny\"");
    let some = "\"src/a\" = \"allow\"";
    for (write, edit, expected) in [
        (everything, "", [None, None, None, None]),
        ("", everything, [None, None, None, None]),
        (
            everything,
            everything,
            [Some(true), Some(true), Some(true), None],
        ),
        (
            everything,
            &but_secret,
            [Some(true), Some(true), Some(false), None],
        ),
        ("", &but_secret, [None, None, Some(false), None]),
        (some, some, [Some(true), None, None, None]),
    ] {
        let rules =
            format!("[agent.build.permission]\nwrite = {{ {write} }}\nedit = {{ {edit} }}\n");
        configure_rules(&state, session, &rules).await;
        for (input, expected) in [&one, &two, &secret, &unreadable].into_iter().zip(expected) {
            let answer = opencode_answer(&state, session, "edit", input).await;
            assert_eq!(answer, expected, "{rules}{input}");
        }
    }
    drop(state);
}

#[tokio::test]
async fn tools_of_opencode_are_off_by_every_name_that_bcode_uses() {
    const TEST: &str = "harness::tool_invocation::tests::cross_harness::tools_of_opencode_are_off_by_every_name_that_bcode_uses";
    const MARKER: &str = "BCODE_SERVER_ISOLATED_OPENCODE_NAMES";
    if std::env::var_os(MARKER).is_none() {
        run_with_own_permissions_state(TEST, MARKER);
        return;
    }
    let state_file = std::env::var_os(PERMISSIONS_STATE).expect("state file");
    let (_root, state, session) = approvals_fixture().await;
    configure_rules(&state, session, "").await;
    let here = serde_json::json!({ "path": "." });
    // Nothing here says what the call is for.
    let nothing = serde_json::json!({ "resources": ["x"] });
    for (tool, input, tools, expected) in [
        ("grep", &here, "", Some(true)),
        ("grep", &here, "\"filesystem.read\" = false", Some(false)),
        (
            "grep",
            &here,
            "grep = true\n\"filesystem.read\" = false",
            Some(false),
        ),
        (
            "grep",
            &here,
            "grep = false\n\"filesystem.read\" = true",
            Some(false),
        ),
        // Bcode has no `glob`, so the name belongs to the tool of OpenCode alone.
        (
            "glob",
            &here,
            "glob = true\n\"filesystem.read\" = false",
            Some(true),
        ),
        ("shell", &nothing, "", None),
        ("shell", &nothing, "\"shell.run\" = false", Some(false)),
        ("edit", &nothing, "", None),
        ("edit", &nothing, "\"filesystem.edit\" = false", Some(false)),
        ("edit", &nothing, "write = false", Some(false)),
        (
            "edit",
            &nothing,
            "edit = true\n\"filesystem.write\" = false",
            Some(false),
        ),
    ] {
        std::fs::write(&state_file, format!("[agent.build.tools]\n{tools}\n")).expect("state");
        let answer = opencode_answer(&state, session, tool, input).await;
        assert_eq!(answer, expected, "{tool} {input}: {tools}");
    }
    drop(state);
}

#[tokio::test]
async fn a_native_write_meets_the_write_rules_and_the_edit_rules() {
    use HarnessNativeVerdictKind::{Deny, Pass};
    let (_root, state, session) = approvals_fixture().await;
    let rules = "[agent.build.permission]\nwrite = { \"**/no-write\" = \"deny\" }\n\
                 edit = { \"**\" = \"allow\", \"**/no-edit\" = \"deny\" }\n";
    configure_rules(&state, session, rules).await;
    for (path, expected) in [
        ("src/no-write", [Deny, Pass, Pass, Pass]),
        ("src/no-edit", [Deny; 4]),
        ("src/other", [Pass; 4]),
    ] {
        let verdicts = judged(&state, session, &file_changes(path)).await;
        let decisions: Vec<_> = verdicts.iter().map(|(decision, _)| *decision).collect();
        assert_eq!(decisions, expected, "{path}");
    }

    // An approval that Claude Code asks for is decided by the same rules.
    let request = |id: &str, path: &str| {
        let input = serde_json::json!({ "file_path": path }).to_string();
        let kind = HarnessInteractionKind::Approval;
        native_request(session, id, kind, Some("Write"), &input)
    };
    let page = [
        request("no-write", "src/no-write"),
        request("other", "src/other"),
    ];
    let decided = decide_page(&state, session, CLAUDE_PLUGIN_ID, &page, &[]).await;
    assert_eq!(
        decided
            .iter()
            .map(|decision| (decision.request_id.as_str(), decision.approved))
            .collect::<Vec<_>>(),
        [("no-write", false), ("other", true)]
    );
    drop(state);
}

/// The notes about unreadable permissions in the history of `session`.
async fn permission_notes(state: &ServerState, session: SessionId) -> usize {
    let history = state.sessions.session_history(session).await;
    history
        .expect("history")
        .iter()
        .filter(|event| {
            matches!(
                &event.kind,
                bcode_session_models::SessionEventKind::PluginStatusNote { note_id, .. }
                    if note_id == "permissions-load"
            )
        })
        .count()
}

#[tokio::test]
async fn native_calls_ask_while_a_part_of_the_rules_cannot_be_read() {
    use HarnessNativeVerdictKind::{Ask, Deny, Pass};
    const TEST: &str = "harness::tool_invocation::tests::cross_harness::native_calls_ask_while_a_part_of_the_rules_cannot_be_read";
    const MARKER: &str = "BCODE_SERVER_ISOLATED_NATIVE_PERMISSIONS";
    if std::env::var_os(MARKER).is_none() {
        run_with_own_permissions_state(TEST, MARKER);
        return;
    }
    let state_file = std::env::var_os(PERMISSIONS_STATE).expect("state file");
    let (_root, state, session) = approvals_fixture().await;
    let rules =
        format!("{BUILD_RULES}write = {{ \"**\" = \"allow\", \"**/secret\" = \"deny\" }}\n");
    let bash = |command: &str| ("Bash", serde_json::json!({ "command": command }));
    let calls = [
        bash("ls"),
        bash("curl https://x.test"),
        bash("rm x"),
        bash("cargo publish"),
        ("Write", serde_json::json!({ "file_path": "secret" })),
        ("Read", serde_json::json!({ "file_path": "a" })),
        ("Grep", serde_json::json!({ "pattern": "KEY" })),
    ];
    let decisions = async |rules: &str, remembered: &str| {
        std::fs::write(&state_file, remembered).expect("state");
        configure_rules(&state, session, rules).await;
        judged(&state, session, &calls)
            .await
            .into_iter()
            .map(|(decision, _)| decision)
            .collect::<Vec<_>>()
    };
    let remembered = "[agent.build.permission]\ncommand = { \"cargo *\" = \"deny\" }\n";
    assert_eq!(
        decisions(&rules, remembered).await,
        [Pass, Pass, Deny, Deny, Deny, Pass, Pass]
    );
    assert_eq!(permission_notes(&state, session).await, 0);

    // The denial of `secret` cannot be read any more, so nothing that changes something passes.
    let mistyped = rules.replace("**/secret", "**/[secret");
    assert_eq!(
        decisions(&mistyped, remembered).await,
        [Ask, Ask, Deny, Deny, Ask, Pass, Pass]
    );
    assert_eq!(offers_searches(&state, session).await, [false; 2]);
    // The approval that Claude Code then asks for is left to the user, without a second note.
    let input = calls[4].1.to_string();
    let kind = HarnessInteractionKind::Approval;
    let page = [native_request(
        session,
        "secret",
        kind,
        Some("Write"),
        &input,
    )];
    let decided = decide_page(&state, session, CLAUDE_PLUGIN_ID, &page, &[]).await;
    assert_eq!(decided, []);
    assert_eq!(permission_notes(&state, session).await, 1);

    // Without the whole file its denials are unknown, also those of reading.
    let damaged = "[agent.build.permission\ncommand = { \"cargo *\" = \"deny\" }\n";
    assert_eq!(
        decisions(&rules, damaged).await,
        [Ask, Ask, Deny, Ask, Deny, Ask, Ask]
    );
    assert_eq!(offers_searches(&state, session).await, [true; 2]);
    // One entry that cannot be read leaves the other remembered denials.
    let one_mistake = remembered.replace(" }", ", \"make *\" = \"dney\" }");
    assert_eq!(
        decisions(&rules, &one_mistake).await,
        [Ask, Ask, Deny, Deny, Deny, Pass, Pass]
    );

    // An agent that nobody attends is refused, but a read that a readable rule asks about is not
    // left to the settings of Claude Code either.
    let unattended =
        format!("{mistyped}read = {{ \"**\" = \"ask\" }}\nrefuse_instead_of_asking = true\n");
    assert_eq!(
        decisions(&unattended, remembered).await,
        [Deny, Deny, Deny, Deny, Deny, Ask, Ask]
    );
    drop(state);
}

#[tokio::test]
async fn a_native_read_whose_path_cannot_be_read_is_asked_for() {
    use HarnessNativeVerdictKind::{Ask, Deny, Pass};
    let (_root, state, session) = approvals_fixture().await;
    let calls = [
        ("Read", serde_json::json!({})),
        ("Read", serde_json::json!({ "file_path": [".env"] })),
        ("LS", serde_json::json!({})),
        ("LS", serde_json::json!({ "path": [".env"] })),
        ("Grep", serde_json::json!({ "pattern": "KEY" })),
        (
            "Grep",
            serde_json::json!({ "pattern": "KEY", "path": [".env"] }),
        ),
    ];
    let verdicts = judged(&state, session, &calls).await;
    let decisions: Vec<_> = verdicts.iter().map(|(decision, _)| *decision).collect();
    assert_eq!(decisions, [Ask, Ask, Pass, Ask, Pass, Ask]);
    let grep_search = [native_request(
        session,
        "search",
        HarnessInteractionKind::Approval,
        Some("grep_search"),
        r#"{"Query":"KEY"}"#,
    )];
    let decide = async || {
        decide_page(&state, session, ANTIGRAVITY_PLUGIN_ID, &grep_search, &[])
            .await
            .into_iter()
            .map(|decision| (decision.approved, decision.reason.is_some()))
            .collect::<Vec<_>>()
    };
    assert_eq!(decide().await, []);

    // What is off is refused all the same.
    for off in [
        "[agent.build.tools]\n\"filesystem.read\" = false\n",
        "[tools]\ndisabled = [\"filesystem.read\"]\n",
        "[agent.build.permission.tools]\n\"filesystem.read\" = \"deny\"\n",
    ] {
        configure_rules(&state, session, off).await;
        for (decision, reason) in judged(&state, session, &calls).await {
            assert_eq!((decision, reason.is_some()), (Deny, true), "{off}");
        }
        assert_eq!(decide().await, [(false, true)], "{off}");
    }
    drop(state);
}

#[tokio::test]
async fn a_native_search_is_refused_where_a_read_rule_denies_something() {
    use HarnessNativeVerdictKind::{Deny, Pass};
    let (root, state, session) = approvals_fixture().await;
    std::fs::create_dir_all(root.path().join("src")).expect("directory");
    std::fs::write(root.path().join("src/lib.rs"), "").expect("file");
    let cwd = root.path().display().to_string();
    let grep = |path: &str| {
        (
            "Grep",
            serde_json::json!({ "pattern": "KEY", "path": path, "glob": ".env" }),
        )
    };
    let calls = [
        grep("."),
        grep("src"),
        grep("src/lib.rs"),
        ("Grep", serde_json::json!({ "pattern": "KEY" })),
        ("Glob", serde_json::json!({ "pattern": "*" })),
        (
            "Glob",
            serde_json::json!({ "pattern": format!("{cwd}/private/*"), "path": "src" }),
        ),
        ("Read", serde_json::json!({ "file_path": "src/lib.rs" })),
    ];
    let private = format!("\"{cwd}/private/**\" = \"deny\"");
    let only_here = format!("\"**\" = \"deny\", \"{cwd}/**\" = \"allow\"");
    let everywhere = "\"**/.env*\" = \"deny\"";
    for (read, expected) in [
        (everywhere, [Deny, Deny, Pass, Deny, Deny, Deny, Pass]),
        (&private, [Deny, Pass, Pass, Deny, Deny, Deny, Pass]),
        ("\"**\" = \"ask\"", [Pass; 7]),
        ("", [Pass; 7]),
    ] {
        let rules = format!("[agent.build.permission]\nread = {{ {read} }}\n");
        configure_rules(&state, session, &rules).await;
        let verdicts = judged(&state, session, &calls).await;
        let decisions: Vec<_> = verdicts.iter().map(|(decision, _)| *decision).collect();
        assert_eq!(decisions, expected, "{read}");
        if let (Deny, reason) = &verdicts[3] {
            let reason = reason.as_deref().expect("reason");
            assert!(reason.contains("a single file"), "{reason}");
            assert!(!reason.contains("filesystem."), "no harness runs: {reason}");
        }
        // Bcode's own searches take their place where they can be refused, and only there.
        for plugin_id in ALL_HARNESS_PLUGIN_IDS {
            let tools = super::super::resolve_exposed_tools(
                &state,
                session,
                plugin_id,
                "instance",
                "build",
                &TurnExecutionOptions::default(),
            )
            .await
            .expect("tools");
            let offers = |name: &str| tools.iter().any(|tool| tool.definition.name == name);
            // Codex has no search of its own, and is offered them anyway.
            let expected = read.contains("deny") || plugin_id == CODEX_PLUGIN_ID;
            for search in ["filesystem.grep", "filesystem.find"] {
                assert_eq!(offers(search), expected, "{plugin_id} {read}");
            }
            assert!(!offers("shell.run"));
        }
    }

    // Rules that allow the whole project deny nothing in it.
    let rules = format!("[agent.build.permission]\nread = {{ {only_here} }}\n");
    configure_rules(&state, session, &rules).await;
    let outside = ("Glob", serde_json::json!({ "pattern": "../*" }));
    let verdicts = judged(&state, session, &[calls[3].clone(), outside]).await;
    let decisions: Vec<_> = verdicts.iter().map(|(decision, _)| *decision).collect();
    assert_eq!(decisions, [Pass, Deny]);

    // An approval that the native agent asks for meets the same rules.
    configure_rules(
        &state,
        session,
        &format!("[agent.build.permission]\nread = {{ {everywhere} }}\n"),
    )
    .await;
    for (plugin_id, tool, input) in [
        (
            ANTIGRAVITY_PLUGIN_ID,
            "grep_search",
            r#"{"SearchPath":"src","Query":"KEY"}"#,
        ),
        (
            OPENCODE_PLUGIN_ID,
            "grep",
            r#"{"path":".","pattern":"KEY","include":".env"}"#,
        ),
        (OPENCODE_PLUGIN_ID, "glob", r#"{"path":".","pattern":"*"}"#),
    ] {
        let approval = HarnessInteractionKind::Approval;
        let page = [native_request(
            session,
            "search",
            approval,
            Some(tool),
            input,
        )];
        let decided = decide_page(&state, session, plugin_id, &page, &[]).await;
        assert_eq!(decided.len(), 1, "{plugin_id} {tool}");
        assert!(!decided[0].approved, "{plugin_id} {tool}");
    }
    drop(state);
}

#[tokio::test]
async fn a_refused_search_names_only_the_searches_that_the_agent_has() {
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
    let state = bundled_cross_harness_server(sessions, &[]);
    let (session, _, _) =
        configure_harness_session(&state, root.path(), "claude", CLAUDE_PLUGIN_ID).await;
    let search = [("Grep", serde_json::json!({ "pattern": "KEY" }))];
    for (more, named) in [
        ("", ["filesystem.grep", "filesystem.find"].as_slice()),
        (
            "[agent.build.tools]\n\"filesystem.grep\" = false\n",
            &["filesystem.find"],
        ),
        ("[harness.tools]\nmode = \"none\"\n", &[]),
        // Nothing takes the place of a search that is off, also where Bcode's are there anyway.
        (
            "[agent.build.tools]\n\"filesystem.read\" = false\n[harness.tools]\nmode = \"all\"\n",
            &[],
        ),
    ] {
        let rules =
            format!("[agent.build.permission]\nread = {{ \"**/.env*\" = \"deny\" }}\n{more}");
        configure_rules(&state, session, &rules).await;
        let verdicts = judged(&state, session, &search).await;
        assert_eq!(verdicts[0].0, HarnessNativeVerdictKind::Deny);
        let reason = verdicts[0].1.as_deref().expect("reason");
        for search in ["filesystem.grep", "filesystem.find"] {
            assert_eq!(reason.contains(search), named.contains(&search), "{reason}");
        }
    }
    drop(state);
}

#[tokio::test]
async fn a_native_search_asks_where_a_read_rule_asks_about_something_below() {
    let (_root, state, session) = approvals_fixture().await;
    let rules = "[agent.build.permission]\nread = { \"**/.env*\" = \"ask\" }\n";
    let approval = HarnessInteractionKind::Approval;
    for (plugin_id, tool, input) in [
        (
            ANTIGRAVITY_PLUGIN_ID,
            "grep_search",
            r#"{"SearchPath":"src"}"#,
        ),
        (
            ANTIGRAVITY_PLUGIN_ID,
            "find_by_name",
            r#"{"SearchDirectory":"src","Pattern":"*"}"#,
        ),
        (OPENCODE_PLUGIN_ID, "grep", r#"{"path":"."}"#),
        (OPENCODE_PLUGIN_ID, "glob", r#"{"path":"."}"#),
    ] {
        let page = [native_request(
            session,
            "search",
            approval,
            Some(tool),
            input,
        )];
        configure_rules(&state, session, rules).await;
        let decided = decide_page(&state, session, plugin_id, &page, &[]).await;
        assert_eq!(decided, [], "{plugin_id} {tool}: the user answers");
        let unattended = format!("{rules}refuse_instead_of_asking = true\n");
        configure_rules(&state, session, &unattended).await;
        let decided = decide_page(&state, session, plugin_id, &page, &[]).await;
        assert!(unasked_reason(&decided[0]).contains("**/.env*"));
        configure_rules(&state, session, "").await;
        let decided = decide_page(&state, session, plugin_id, &page, &[]).await;
        assert!(decided[0].approved, "{plugin_id} {tool}");
    }
    // Claude Code's own settings answer what a rule only asks about.
    configure_rules(&state, session, rules).await;
    let search = [("Grep", serde_json::json!({ "pattern": "KEY" }))];
    let verdicts = judged(&state, session, &search).await;
    assert_eq!(verdicts[0].0, HarnessNativeVerdictKind::Pass);
    drop(state);
}

#[tokio::test]
async fn named_child_agents_obey_ancestor_denials_for_native_and_bcode_calls() {
    let (root, state, parent) = approvals_fixture().await;
    let child = create_child(&state.sessions, parent, root.path()).await.id;
    let grandchild = create_child(&state.sessions, child, root.path()).await.id;
    let config = r#"
        [agent.plan.permission.command]
        "echo secret" = "deny"
        [agent.build.permission.command]
        "*" = "allow"
    "#;
    for session in [parent, child, grandchild] {
        configure_rules(&state, session, config).await;
        state
            .sessions
            .set_current_agent(
                session,
                if session == parent { "plan" } else { "build" }.into(),
            )
            .await
            .unwrap();
    }
    for session in [child, grandchild] {
        assert!(!decide_bash(&state, session, "echo secret").await.0);
        let call = bcode_model::ToolCall {
            id: "shell".into(),
            name: "shell.run".into(),
            arguments: serde_json::json!({"command":"echo secret"}),
        };
        let facts = bcode_agent_profile::ToolPolicyAuthorizationMetadata {
            requires_permission: true,
            aliases: Vec::new(),
            compatibility_aliases: Vec::new(),
            capabilities: Vec::new(),
            permission_category: Some("command".into()),
            operation: bcode_agent_profile::ToolPolicyOperation::Command {
                command: Some("echo secret".into()),
                analysis: Some(
                    bcode_shell_command_analysis::analyze(
                        &bcode_shell_command_analysis_models::ShellAnalysisRequest::posix(
                            "echo secret".to_owned(),
                        ),
                    )
                    .unwrap(),
                ),
                analysis_error: None,
            },
            summary: None,
        };
        let answer = crate::evaluate_agent_tool_policy_with_metadata(
            &state, session, "build", &call, &facts, None,
        )
        .await;
        assert_eq!(answer.decision, bcode_agent_profile::AgentDecision::Deny);
    }
    state
        .sessions
        .set_current_agent(parent, "build".into())
        .await
        .unwrap();
    assert!(decide_bash(&state, grandchild, "echo secret").await.0);
}

#[tokio::test]
async fn a_clients_extra_denial_stays_with_the_session_across_context_changes() {
    let (root, state, session) = approvals_fixture().await;
    let other = state
        .sessions
        .create_session(None, root.path().into())
        .await
        .unwrap()
        .id;
    let context = |rules: &str| {
        let config: bcode_config::BcodeConfig = toml::from_str(rules).unwrap();
        ClientRuntimeContext {
            effective_config_toml: Some(Box::new(
                bcode_config::encode_effective_config(&config).unwrap(),
            )),
            ..Default::default()
        }
    };
    let strict = context(
        r#"[agent.build.permission.command]
        "echo restricted" = "deny""#,
    );
    let wider = context(
        r#"[agent.build.permission.command]
        "echo restricted" = "allow""#,
    );
    state
        .set_session_config_from_runtime_context(session, Some(&strict))
        .await;
    for runtime in [None, Some(&wider)] {
        state
            .set_session_config_from_runtime_context(session, runtime)
            .await;
        assert!(!decide_bash(&state, session, "echo restricted").await.0);
    }
    assert_eq!(
        state.session_config(other).await.agent,
        state.startup_config.agent
    );
    let admission = crate::admission_execution_descriptor(
        &state,
        session,
        &crate::SessionModelSelection::default(),
        Some(&wider),
        &bcode_session_models::TurnAdmissionMetadata::default(),
    )
    .await
    .unwrap_err();
    assert!(admission.to_string().contains("permission rules differ"));
}

#[tokio::test]
async fn child_paths_start_in_the_child_when_the_parent_judges_them() {
    use HarnessNativeVerdictKind::{Ask, Deny, Pass};
    let (root, state, parent) = approvals_fixture().await;
    let sub = root.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    let child = create_child(&state.sessions, parent, &sub).await.id;
    let cwd = root.path().display();
    let rules = format!(
        r#"[agent.build.permission]
    command = {{ "*" = "allow" }}
    command_patterns = {{ "git stash ..." = "deny" }}
    read = {{ "{cwd}/sub/secret" = "deny", "{cwd}/sibling" = "deny" }}
    write = {{ "**" = "allow", "{cwd}/sub/secret" = "deny" }}
    edit = {{ "**" = "allow", "{cwd}/sub/secret" = "deny" }}
    "#
    );
    configure_rules(&state, parent, &rules).await;
    configure_rules(
        &state,
        child,
        r#"[agent.build.permission]
    command = { "*" = "allow" }
    write = { "**" = "allow" }
    edit = { "**" = "allow" }"#,
    )
    .await;
    let calls = [
        ("Read", serde_json::json!({"file_path":"secret"})),
        ("Read", serde_json::json!({"file_path":"../sibling"})),
        ("Read", serde_json::json!({"file_path":"public"})),
        ("Grep", serde_json::json!({"pattern":"x"})),
        ("Write", serde_json::json!({"file_path":"secret"})),
        ("Edit", serde_json::json!({"file_path":"secret"})),
        ("Bash", serde_json::json!({"command":"cat < secret"})),
        ("Bash", serde_json::json!({"command":"echo x > secret"})),
        ("Bash", serde_json::json!({"command":"git \"$operation\""})),
        ("Bash", serde_json::json!({"command":"git stash pop"})),
    ];
    let verdicts = judged(&state, child, &calls).await;
    assert_eq!(
        verdicts
            .iter()
            .map(|(decision, _)| *decision)
            .collect::<Vec<_>>(),
        [Deny, Deny, Pass, Deny, Deny, Deny, Deny, Deny, Ask, Deny],
        "{verdicts:?}"
    );
    assert_eq!(offers_searches(&state, child).await, [true, true]);
}

#[tokio::test]
async fn rejected_messages_and_skills_leave_the_session_context_untouched() {
    let (_root, state, session) = approvals_fixture().await;
    configure_rules(
        &state,
        session,
        r#"[agent.build.permission]
        command = { "*" = "deny" }"#,
    )
    .await;
    let mut config = bcode_config::BcodeConfig::default();
    config.skills.enabled = false;
    let context = ClientRuntimeContext {
        effective_config_toml: Some(Box::new(
            bcode_config::encode_effective_config(&config).unwrap(),
        )),
        config_launch: Some(Box::default()),
        ..Default::default()
    };
    let client = bcode_session_models::ClientId::new();
    state
        .set_client_runtime_context(client, Some(context.clone()))
        .await;
    let before = state.session_config(session).await;
    let result = crate::enqueue_user_message_command_inner(
        &state,
        session,
        client,
        Some(context),
        "no".into(),
        bcode_ipc::PromptPlacement::FollowUp,
        TurnExecutionOptions::default(),
    )
    .await;
    assert!(matches!(
        result,
        Err(crate::ServerError::Session(
            bcode_session::SessionError::TurnAdmission(
                bcode_session_models::TurnAdmissionMetadataError::PermissionConfigMismatch
            )
        ))
    ));
    let result = crate::session_operations::invoke_skill(
        &state,
        client,
        session,
        bcode_skill_models::SkillId::new("example"),
        String::new(),
        String::new(),
        TurnExecutionOptions::default(),
    )
    .await;
    assert!(matches!(
        result,
        Err(crate::session_operations::InvokeSkillError::Invalid(
            bcode_session::SessionError::TurnAdmission(
                bcode_session_models::TurnAdmissionMetadataError::PermissionConfigMismatch
            )
        ))
    ));
    assert_eq!(
        state.session_config(session).await.skills.enabled,
        before.skills.enabled
    );
    assert!(
        !state
            .session_external_configs
            .lock()
            .await
            .contains(&session)
    );
    assert!(
        !state
            .session_config_launches
            .lock()
            .await
            .contains_key(&session)
    );
    assert!(!state.session_skills.lock().await.contains_key(&session));
}
