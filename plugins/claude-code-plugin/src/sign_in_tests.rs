use super::*;
use serde_json::json;

fn plan() -> SignInPlan {
    serde_json::from_value(json!({"accounts":[
        {"subscription":"WORK"}, {"subscription":"HOME"}, {"api_credit":"EXTRA"}
    ]}))
    .unwrap()
}

fn options(resume: bool) -> LaunchOptions {
    let instance = crate::tests::harness_instance();
    let config: InstanceConfig = serde_json::from_value(json!({
        "executable": instance.executable, "config_directory": instance.config_namespace,
        "exact_version":"2.1.308 (Claude Code)", "verified_native_auth":true,
        "billing":{"route":"native","environment":false}
    }))
    .unwrap();
    config
        .options(&instance, "/tmp".into(), resume.then(|| "native".into()))
        .unwrap()
}

fn fake(key: &str) -> Option<String> {
    match key {
        "BCODE_CLAUDE_SUBSCRIPTION_WORK" => Some("synthetic-one".into()),
        "BCODE_CLAUDE_SUBSCRIPTION_HOME" => Some("synthetic-two".into()),
        "BCODE_CLAUDE_API_CREDIT_EXTRA" => Some("synthetic-paid".into()),
        _ => None,
    }
}

#[test]
fn only_limits_can_advance_and_return_is_in_order() {
    let accounts = Accounts::default();
    let mut plan = plan();
    plan.return_delay_seconds = 7;
    let select = |at| {
        accounts
            .select(
                &plan,
                ("instance", Some("a")),
                &mut options(false),
                at,
                fake,
            )
            .unwrap()
    };
    let first = select(10);
    assert_eq!(first.account.name(), "WORK");
    assert!(
        accounts
            .select(
                &plan,
                ("instance", Some("a")),
                &mut options(false),
                10,
                |_| None
            )
            .is_err()
    );
    assert_eq!(select(10).account.name(), "WORK");
    first.record(10, &HarnessUsageLimit::new(Some(20), None));
    let second = select(11);
    assert_eq!(second.account.name(), "HOME");
    second.record(11, &HarnessUsageLimit::default());
    assert!(select(26).account.paid());
    assert_eq!(select(27).account.name(), "WORK");
}

#[test]
fn disabled_credit_is_never_read_and_switching_can_be_pinned() {
    let accounts = Accounts::default();
    let mut plan = plan();
    let select = |plan: &SignInPlan, session: &str, resume| {
        accounts.select(
            plan,
            ("instance", Some(session)),
            &mut options(resume),
            12,
            fake,
        )
    };
    let first = select(&plan, "a", false).unwrap();
    first.record(12, &HarnessUsageLimit::default());
    plan.switching = Switching::NewSessions;
    assert!(select(&plan, "unknown", true).is_err());
    let mut second = select(&plan, "b", false).unwrap();
    assert!(select(&plan, "b", true).is_err());
    second.commit().unwrap();
    second.record(12, &HarnessUsageLimit::default());
    assert_eq!(select(&plan, "b", true).unwrap().account.name(), "HOME");
    plan.disable_api_credit = true;
    assert!(
        accounts
            .select(
                &plan,
                ("instance", Some("c")),
                &mut options(false),
                12,
                |_| panic!("read a key")
            )
            .is_err()
    );
    plan.switching = Switching::Never;
    assert_eq!(select(&plan, "c", false).unwrap().account.name(), "WORK");
    plan.accounts.swap(0, 2);
    assert!(select(&plan, "c", false).is_err());
}

#[test]
fn invalid_names_or_duplicates_never_select_an_environment_variable() {
    for name in ["", "a", "HOME", "KEY\n", "../X"] {
        let mut plan = plan();
        plan.accounts[0] = SignIn::Subscription(name.into());
        assert!(
            Accounts::default()
                .select(
                    &plan,
                    ("instance", Some("a")),
                    &mut options(false),
                    10,
                    |_| panic!("credential lookup")
                )
                .is_err()
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn fake_claude_resumes_with_next_account_only_after_an_explicit_new_launch() {
    use bcode_claude_code::{ClaudeSession, Event, NativeMessage};
    const ID: &str = "11111111-1111-4111-8111-111111111111";
    let accounts = Accounts::default();
    let directory = tempfile::tempdir().unwrap();
    for (index, expected) in ["WORK", "HOME", "EXTRA"].into_iter().enumerate() {
        let mut launch = options(index != 0);
        launch.config_directory = directory.path().into();
        launch.cwd = directory.path().into();
        launch.executable = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../packages/claude-code/tests/fixtures/fake-claude.sh")
            .canonicalize()
            .unwrap();
        launch.resume_session_id = (index != 0).then(|| ID.to_owned());
        launch
            .environment
            .0
            .insert("ANTHROPIC_BASE_URL".into(), "wrong".into());
        let selected = accounts
            .select(&plan(), ("instance", Some(ID)), &mut launch, now(), fake)
            .unwrap();
        let HarnessObservationKind::Diagnostic { message, .. } = selected.notice() else {
            panic!()
        };
        assert!(message.contains(expected));
        assert_eq!(message.contains("paid API credit"), index == 2);
        assert!(!message.contains("synthetic"));
        assert!(!launch.environment.0.contains_key("ANTHROPIC_BASE_URL"));
        launch
            .environment
            .0
            .insert("FAKE_CASE".into(), "account_limit".into());
        let mut session = if index == 0 {
            ClaudeSession::spawn_new(launch, ID).await
        } else {
            ClaudeSession::spawn(launch).await
        }
        .unwrap();
        let client = session.client();
        client.initialize().await.unwrap();
        client
            .submit(if index == 0 { "start" } else { "continue" }, Some(ID))
            .await
            .unwrap();
        let mut normalizer = crate::tests::normalizer();
        normalizer.sign_in = Some(selected);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let event = session.next_event().await.unwrap();
                if let Event::Message(NativeMessage::Result(value)) = &event {
                    assert_eq!(value["result"], expected);
                    let observations = normalizer.event(event);
                    assert_eq!(
                        observations
                            .iter()
                            .any(|o| HarnessUsageLimit::from_observation(&o.kind).is_some()),
                        index < 2
                    );
                    break;
                }
            }
        })
        .await
        .unwrap();
        session.close().await;
    }
}

#[test]
fn only_the_exact_instance_may_use_a_plan() {
    let instance = crate::tests::harness_instance();
    let binding = json!({
        "instance": instance.instance_id,
        "executable": instance.executable,
        "profile": instance.auth.profile,
        "config_namespace": instance.config_namespace,
        "plan": {"accounts":[{"subscription":"HOME"}]}
    });
    let resolve = |value: serde_json::Value| bound_plan(&value.to_string(), &instance);
    assert!(resolve(json!([binding])).unwrap().is_some());
    assert!(resolve(json!([binding, binding])).is_err());
    for field in ["profile", "executable", "config_namespace", "unexpected"] {
        let mut wrong = binding.clone();
        wrong[field] = json!("other");
        assert!(resolve(json!([wrong])).is_err());
    }
    let mut other = binding;
    other["instance"] = json!("other");
    assert!(resolve(json!([other])).unwrap().is_none());
}

#[tokio::test]
async fn cancelled_open_never_reserves_a_process_or_starts_authentication() {
    let context = crate::ProductInvocationContext::default();
    let instance = crate::tests::harness_instance();
    let config: InstanceConfig = serde_json::from_value(json!({
        "executable": instance.executable, "config_directory": instance.config_namespace,
        "exact_version": "fixture"
    }))
    .unwrap();
    let credential = crate::InvocationCredential::read(&context, &config, &instance).await;
    let open = crate::HarnessOpenRequest {
        context: None,
        open_id: "open".into(),
        session_id: "11111111-1111-4111-8111-111111111111".into(),
        generation: 1,
        working_directory: "/tmp".into(),
        resume: None,
        parent_assistance: None,
        bridged_tools: Vec::new(),
    };
    let mut state = crate::PluginState::default();
    context.cancellation.cancel();
    assert!(matches!(
        state
            .open_with_model(&instance, &open, &config, &credential, None)
            .await,
        Err(HarnessFailure::Unavailable)
    ));
    assert!(state.opens.is_empty() && state.processes.is_empty() && state.tool_queues.is_empty());
}

#[test]
fn assistant_limit_without_result_rests_the_selected_account() {
    use bcode_claude_code::{Event, NativeMessage};
    let accounts = Accounts::default();
    let select = || {
        accounts
            .select(
                &plan(),
                ("instance", None),
                &mut options(false),
                now(),
                fake,
            )
            .unwrap()
    };
    let mut normalizer = crate::tests::normalizer();
    normalizer.sign_in = Some(select());
    normalizer.event(Event::Message(NativeMessage::Notice(json!({
        "type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":now()+600}
    }))));
    let reply = |parent| {
        Event::Message(NativeMessage::Assistant(json!({
            "type":"assistant", "uuid":"11111111-1111-4111-8111-000000000012", "error":"rate_limit",
            "parent_tool_use_id":parent, "message":{"role":"assistant", "model":"fixture",
            "content":[{"type":"text","text":"limit"}]}
        })))
    };
    normalizer.event(reply(json!("subagent")));
    assert_eq!(select().account.name(), "WORK");
    normalizer.event(reply(json!(null)));
    assert_eq!(select().account.name(), "HOME");
}

#[test]
fn exhausted_disabled_and_missing_have_distinct_failures() {
    let accounts = Accounts::default();
    let mut plan = plan();
    plan.accounts.drain(..2);
    let select = |plan: &SignInPlan, read| {
        accounts.select(plan, ("instance", None), &mut options(false), 10, read)
    };
    assert!(matches!(
        select(&plan, (|_: &str| None) as fn(&str) -> Option<String>),
        Err(HarnessFailure::Authentication)
    ));
    select(&plan, fake)
        .unwrap()
        .record(10, &HarnessUsageLimit::default());
    assert!(matches!(
        select(&plan, fake),
        Err(HarnessFailure::Unavailable)
    ));
    plan.disable_api_credit = true;
    assert!(matches!(select(&plan, fake), Err(HarnessFailure::Policy)));
}

#[test]
fn full_pin_store_evicts_by_insertion_and_only_on_commit() {
    let accounts = Accounts::default();
    let mut plan = plan();
    plan.switching = Switching::NewSessions;
    let mut health = accounts.0.lock().unwrap();
    for id in 0..4096 {
        health.pins.push_back((
            ("instance".into(), format!("old-{id}")),
            plan.accounts[0].clone(),
        ));
    }
    drop(health);
    for id in ["a", "b"] {
        let mut choice = accounts
            .select(&plan, ("instance", Some(id)), &mut options(false), 10, fake)
            .unwrap();
        choice.commit().unwrap();
    }
    let health = accounts.0.lock().unwrap();
    assert_eq!(health.pins.len(), 4096);
    assert_eq!(health.pins.front().unwrap().0.1, "old-2");
    assert_eq!(health.pins[4094].0.1, "a");
}

#[cfg(unix)]
#[path = "sign_in_startup_tests.rs"]
mod startup;
