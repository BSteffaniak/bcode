//! Shared model/backend picker behavior.

use super::*;

#[test]
fn open_intent_preserves_workspace_identity_and_never_inherits_history() {
    let instance = instance();
    let session_id = SessionId::new();
    let cwd = tempfile::tempdir().unwrap();
    let call =
        managed_start_call(instance.clone(), session_id, "open-1".into(), cwd.path()).unwrap();
    assert_eq!(call.session_id, Some(session_id.into()));
    assert_eq!(call.parent_session_id, None);
    assert_eq!(call.assistance_destination_session_id, None);
    assert_eq!(call.harness.instance, instance);
    let bcode_harness_models::HarnessRequestKind::Open { request: open } = call.harness.kind else {
        panic!("expected open")
    };
    assert_eq!(open.session_id, session_id.to_string());
    assert_eq!(open.open_id, "open-1");
    assert_eq!(
        open.working_directory,
        cwd.path().canonicalize().unwrap().to_str().unwrap()
    );
    assert!(open.resume.is_none());
}

fn instance() -> HarnessInstance {
    serde_json::from_value(serde_json::json!({
        "instance_id":"claude", "plugin_id":"bcode.claude-code", "executable":"/opt/claude",
        "config_namespace":"/native/config", "auth":{"provider_id":"claude-code","profile":"native",
        "credential_namespace":"/native/config","custody":"native_managed"}
    }))
    .unwrap()
}

#[test]
fn an_agent_whose_account_or_program_changed_is_another_one() {
    let bound = instance();
    assert!(same_agent(&bound, Some(&instance())));
    let mut account = instance();
    account.auth.profile = "other".into();
    let mut program = instance();
    program.executable = "/opt/other/claude".into();
    for changed in [account, program] {
        assert_eq!(changed.instance_id, bound.instance_id);
        assert!(!same_agent(&bound, Some(&changed)));
    }
    // One that is gone cannot be started either, which the start says.
    assert!(!same_agent(&bound, None));
}

#[test]
fn open_refuses_unavailable_workspace_instead_of_substituting_current_directory() {
    let cwd = tempfile::tempdir().unwrap();
    assert!(
        managed_start_call(
            instance(),
            SessionId::new(),
            "open-1".into(),
            &cwd.path().join("missing")
        )
        .is_err()
    );
}

#[tokio::test]
async fn picker_exit_survives_teardown_and_retains_return_context() {
    let request = ExecutionPickerRequest {
        session_id: Some(SessionId::new()),
        unstarted: None,
        draft: "unsent input".into(),
        working_directory: "/workspace".into(),
        current: crate::model_switcher::inventory::CurrentChoice::default(),
        current_effort: None,
        pending: None,
    };
    let mut budget = crate::runtime::ManagedReentryBudget::default();
    let step = crate::runtime::next_managed_step(
        crate::runtime::ManagedChatExit::ExecutionPicker(Box::new(request.clone())),
        1,
        &mut budget,
    )
    .await;
    let crate::runtime::ManagedJourneyStep::End(
        crate::runtime::ManagedJourneyEnd::ExecutionPicker(returned),
    ) = step
    else {
        panic!("expected picker handoff")
    };
    assert_eq!(*returned, request);
}

#[test]
fn whoever_comes_back_is_in_the_conversation_that_was_left() {
    let mut request = ExecutionPickerRequest {
        session_id: None,
        unstarted: Some(Box::new(crate::agent_start::ChosenAgent {
            label: "Example".into(),
            model: "Large".into(),
        })),
        draft: String::new(),
        working_directory: "/workspace".into(),
        current: crate::model_switcher::inventory::CurrentChoice::default(),
        current_effort: None,
        pending: None,
    };
    let Opening::Unstarted(chosen) = request.origin() else {
        panic!("the chosen agent is still chosen");
    };
    assert_eq!(chosen.model, "Large");
    let session_id = SessionId::new();
    request.session_id = Some(session_id);
    assert!(matches!(request.origin(), Opening::Session(Some(id)) if id == session_id));
}
