//! Every decision Atlas offers for a permission request, through the IPC handler.

use super::*;
use bcode_atlas_tui::bands::live::{CONFIRM, PERMISSION_PRESS};
use bcode_atlas_tui::panel::{
    DOCK_GUARD, Dispatch, Effect, PanelId, SessionPanel, permission_choices,
};
use bcode_session_models::{
    PermissionBatchCorrelation, PermissionRememberOption, PermissionRememberScope,
    PermissionRuleProposal,
};

const TEST: &str =
    "atlas_permission_tests::every_offered_decision_is_accepted_and_remembered_as_it_says";
const MARKER: &str = "BCODE_SERVER_ISOLATED_ATLAS_PERMISSIONS";

/// Run `test` in a process of its own, whose remembered rules go to a temporary directory
/// instead of the user's. `None` in that process.
pub fn run_isolated(test: &str) -> Option<()> {
    if std::env::var_os(MARKER).is_some() {
        return None;
    }
    let home = tempfile::tempdir().expect("home");
    let mut child = std::process::Command::new(std::env::current_exe().expect("test executable"));
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("BCODE_") {
            child.env_remove(name);
        }
    }
    let output = child
        .args(["--exact", test, "--nocapture"])
        .env(MARKER, "1")
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join("config"))
        .env("XDG_STATE_HOME", home.path().join("state"))
        .env("XDG_DATA_HOME", home.path().join("data"))
        .env("BCODE_STATE_DIR", home.path().join("bcode-state"))
        .env(
            "BCODE_PERMISSIONS_STATE",
            home.path().join("permissions.toml"),
        )
        .output()
        .expect("isolated test");
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Some(())
}

fn option(scope: PermissionRememberScope, pattern: String) -> PermissionRememberOption {
    PermissionRememberOption {
        scope,
        rules: vec![PermissionRuleProposal {
            category: "web".into(),
            pattern,
            action: "allow".into(),
        }],
    }
}

/// Request number `round`, one of a batch of two, offering every kind of decision.
fn request(session_id: SessionId, round: usize) -> PendingPermission {
    PendingPermission {
        summary: PermissionSummary {
            permission_id: format!("atlas-{round}"),
            interaction_route: None,
            session_id,
            tool_call_id: format!("call-{round}"),
            tool_name: "web.fetch".into(),
            arguments_json: "{}".into(),
            batch: Some(PermissionBatchCorrelation {
                batch_id: format!("batch-{round}"),
                call_index: 0,
                call_count: 2,
            }),
            agent_id: "build".into(),
            policy_source: Some("skill".into()),
            policy_reason: None,
            can_remember_policy: true,
            resources: Vec::new(),
            remember_options: vec![
                option(
                    PermissionRememberScope::ExactUrls,
                    format!("https://host{round}.example/a"),
                ),
                option(
                    PermissionRememberScope::Hosts,
                    format!("https://host{round}.example/*"),
                ),
            ],
            owner: None,
            native_request: None,
        },
        decision: Arc::new(Mutex::new(None)),
        notify: Arc::new(Notify::new()),
        skill_decision_key: Some(skill_key(round)),
        coordinator: crate::delegated_prompts::CoordinatorView::default(),
    }
}

fn skill_key(round: usize) -> SkillToolDecisionKey {
    SkillToolDecisionKey {
        skill_ids: std::collections::BTreeSet::from([bcode_skill_models::SkillId(format!(
            "skill-{round}"
        ))]),
        tool_name: "web.fetch".into(),
        scope: bcode_skill_models::SkillToolDecisionScope::Workspace {
            workspace_id: "workspace".into(),
        },
    }
}

/// The labels Atlas offers for the pending request the daemon lists, and what pressing number
/// `index` (and confirming it, where Atlas asks) asks the daemon.
async fn press(
    client: &bcode_client::BcodeClient,
    session_id: SessionId,
    index: usize,
) -> (Vec<&'static str>, Dispatch) {
    let listed = client.list_permissions().await.expect("permissions");
    let permissions = bcode_session_view::follow::permission_views(listed, session_id);
    let permission = permissions.first().expect("a pending request").clone();
    let mut view = bcode_session_view::SessionView::new();
    view.set_pending_permissions(permissions);
    let mut panel = SessionPanel::new(PanelId(1), session_id);
    let _ = panel.apply_snapshot(Box::new(view.snapshot().clone()));
    // The request has been on the screen for a while.
    let shown = std::time::Instant::now();
    *panel.dock_painted.get_mut() = Some(permission.permission_id.clone());
    panel.frame_committed(shown);
    let mut press = |choice: &str| {
        let id = &permission.permission_id;
        let press = format!("{PERMISSION_PRESS}{choice}.{id}");
        panel.dock_pressed.get_mut().push(press);
        panel.drain_dock(10, shown + DOCK_GUARD).effects
    };
    let mut effects = press(&index.to_string());
    if effects.is_empty() {
        effects = press(CONFIRM);
    }
    let Some(Effect::Dispatch(dispatch)) = effects.pop() else {
        panic!("decision {index} asks nothing");
    };
    let labels = permission_choices(&permission)
        .into_iter()
        .map(|(_, label)| label)
        .collect();
    (labels, *dispatch)
}

/// The web patterns stored as rules of the agent, and the decision remembered for the skill.
fn remembered(round: usize) -> (Vec<String>, Option<SkillToolDecision>) {
    let host = format!("https://host{round}.example/");
    let stored =
        bcode_config::load_permissions_state_from(&bcode_config::default_permissions_state_path())
            .expect("permission rules");
    let rules = stored
        .get("build")
        .into_iter()
        .flat_map(|agent| agent.permission.web.keys())
        .filter(|pattern| pattern.starts_with(&host))
        .cloned()
        .collect();
    let decision = bcode_settings::SettingsStore::default()
        .skill_tool_decisions()
        .expect("skill decisions")
        .decision_for(&skill_key(round))
        .map(|entry| entry.decision);
    (rules, decision)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_offered_decision_is_accepted_and_remembered_as_it_says() {
    if run_isolated(TEST).is_some() {
        return;
    }
    let state = Arc::new(crate::tests::test_server_state(SessionManager::default()));
    let session_id = state
        .sessions
        .create_session(None, std::env::temp_dir())
        .await
        .expect("session")
        .id;
    let socket_dir = crate::tests::test_socket_dir().expect("IPC socket directory");
    let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket_dir.path().join("atlas.sock"));
    let listener = LocalIpcListener::bind(&endpoint).expect("IPC listener");
    let serving = Arc::clone(&state);
    let server = tokio::spawn(async move {
        while let Ok(stream) = listener.accept().await {
            let state = Arc::clone(&serving);
            tokio::spawn(async move {
                let _ = handle_client(stream, state).await;
            });
        }
    });
    let client = bcode_client::BcodeClient::new(endpoint);

    let (allow, deny) = (SkillToolDecision::Allow, SkillToolDecision::Deny);
    // Label, whether it approves, the path of the web rule stored, the decision for the skill.
    let expected = [
        ("approve once", true, None, None),
        ("remember allow", true, None, Some(allow)),
        ("always allow this URL", true, Some("a"), None),
        ("always allow this host", true, Some("*"), None),
        ("deny once", false, None, None),
        ("remember deny", false, None, Some(deny)),
        ("approve batch", true, None, None),
        ("deny batch", false, None, None),
    ];
    for (round, (label, approved, path, decision)) in expected.iter().enumerate() {
        let pending = request(session_id, round);
        state.pending_permission_batches.lock().unwrap().insert(
            format!("batch-{round}"),
            Arc::new(PendingPermissionBatch {
                session_id,
                decision: Mutex::new(None),
                scoped_closed: std::sync::atomic::AtomicBool::new(false),
            }),
        );
        state
            .pending_permissions
            .lock()
            .await
            .insert(pending.summary.permission_id.clone(), pending.clone());
        let (labels, dispatch) = press(&client, session_id, round).await;
        assert_eq!(labels, expected.each_ref().map(|(label, ..)| *label));
        assert_eq!(
            bcode_atlas_tui::runtime::run_dispatch(&client, None, dispatch.clone()).await,
            Ok(()),
            "{label}"
        );
        assert_eq!(*pending.decision.lock().await, Some(*approved), "{label}");
        let rules = path
            .map(|path| format!("https://host{round}.example/{path}"))
            .into_iter()
            .collect();
        assert_eq!(remembered(round), (rules, *decision), "{label}");
        // The request is settled: the same decision again is refused, and says so.
        let error = bcode_atlas_tui::runtime::run_dispatch(&client, None, dispatch)
            .await
            .expect_err("nothing is pending");
        assert!(error.contains("no longer pending"), "{label}: {error}");
    }
    drop(state);
    server.abort();
}
