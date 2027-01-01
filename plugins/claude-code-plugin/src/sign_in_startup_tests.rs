//! Exercise the real daemon environment boundary in an isolated test process.
use super::*;
use crate::{
    HARNESS_SCHEMA_VERSION, HarnessModelsRequest, HarnessModelsResponseKind, HarnessRequest,
    HarnessRequestKind, HarnessServiceResponseKind, PluginState,
};
use bcode_harness_models::{HarnessAuthRequest, HarnessModelSelection, HarnessModelsRequestKind};
use bcode_provider_auth_models::managed::{AuthCustodyMode, AuthReadiness};
use std::os::unix::fs::PermissionsExt as _;

#[tokio::test]
async fn planned_startup() {
    if let Ok(case) = std::env::var("SYNTHETIC_CLAUDE_CASE") {
        run_case(&case).await;
        return;
    }
    for case in [
        "plan",
        "ambient",
        "paid",
        "signed_out",
        "malformed",
        "mismatch",
    ] {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path();
        let executable = home.join("claude");
        std::fs::copy(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../packages/claude-code/tests/fixtures/fake-claude.sh"),
            home.join("fixture"),
        )
        .unwrap();
        std::fs::write(&executable, r#"#!/bin/sh
case "$CLAUDE_CODE_OAUTH_TOKEN/$ANTHROPIC_API_KEY" in
    synthetic-one/|/synthetic-paid) ;;
    signed-out/)
        if [ "$1" = auth ]; then
            printf '{"loggedIn":false,"authMethod":"oauth_token","configDirectory":"%s"}\n' "$CLAUDE_CONFIG_DIR"
            exit 1
        fi ;;
    *) exit 9 ;;
esac
export FAKE_CASE=account_limit
exec "$CLAUDE_CONFIG_DIR/fixture" "$@"
"#).unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut binding = json!([{
            "instance":"instance", "profile":"native", "executable":executable, "config_namespace":home,
            "plan":{"accounts":[{"subscription":"WORK"}],"switching":"new_sessions","disable_api_credit":true}
        }]);
        if case == "paid" {
            binding[0]["plan"] =
                json!({"accounts":[{"api_credit":"EXTRA"}],"switching":"new_sessions"});
        }
        if case == "mismatch" {
            binding[0]["profile"] = json!("wrong");
        }
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .env_clear()
            .env("HOME", home)
            .env("SYNTHETIC_CLAUDE_CASE", case)
            .env(
                "BCODE_CLAUDE_SIGN_INS",
                if case == "malformed" {
                    "{".into()
                } else {
                    binding.to_string()
                },
            )
            .env(
                "BCODE_CLAUDE_SUBSCRIPTION_WORK",
                if case == "signed_out" {
                    "signed-out"
                } else {
                    "synthetic-one"
                },
            )
            .env("BCODE_CLAUDE_API_CREDIT_EXTRA", "synthetic-paid");
        if case == "ambient" {
            child.env("ANTHROPIC_API_KEY", "forbidden");
        }
        let status = child
            .args(["--exact", "sign_ins::tests::startup::planned_startup"])
            .output()
            .unwrap();
        assert!(
            status.status.success() && home.join("checked").exists(),
            "{case} {}",
            String::from_utf8_lossy(&status.stdout)
        );
    }
}

async fn run_case(case: &str) {
    let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
    let mut instance = crate::tests::harness_instance();
    instance.executable = home.join("claude").to_str().unwrap().into();
    instance.config_namespace = home.to_str().unwrap().into();
    instance
        .auth
        .credential_namespace
        .clone_from(&instance.config_namespace);
    let settings = json!({"executable":instance.executable, "config_directory":home,
        "exact_version":"2.1.308 (Claude Code)", "verified_native_auth":true});
    let config: InstanceConfig = serde_json::from_value(settings.clone()).unwrap();
    let mut context = crate::ProductInvocationContext::default();
    context.config.config = json!({"instances":{"instance":settings}});
    let credential = InvocationCredential::read(&context, &config, &instance).await;
    let mut state = PluginState::default();
    let request = |kind| HarnessRequest {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: "auth".into(),
        instance: instance.clone(),
        kind,
    };
    let models = |kind| HarnessModelsRequest {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: "models".into(),
        instance: instance.clone(),
        kind,
    };
    reject_login(&mut state, &instance, &context, &config, &credential).await;
    let status = state
        .invoke(
            &request(HarnessRequestKind::AuthStatus { verify: false }),
            &config,
            &credential,
        )
        .await;
    let discovery = state
        .invoke_models(
            &models(HarnessModelsRequestKind::DiscoverModels { also: None }),
            &config,
            &credential,
        )
        .await;
    assert!(state.accounts.0.lock().unwrap().pins.is_empty());
    let open = crate::HarnessOpenRequest {
        context: None,
        open_id: "open".into(),
        session_id: "11111111-1111-4111-8111-111111111111".into(),
        generation: 1,
        working_directory: instance.config_namespace.clone(),
        resume: None,
        parent_assistance: None,
        bridged_tools: vec![],
    };
    if matches!(case, "malformed" | "mismatch" | "signed_out") {
        let expected = if case == "signed_out" {
            HarnessFailure::Authentication
        } else {
            HarnessFailure::Policy
        };
        assert_eq!(status.as_ref().err(), Some(&expected));
        assert_eq!(discovery.as_ref().err(), Some(&expected));
        assert_eq!(
            state
                .invoke(
                    &request(HarnessRequestKind::Open { request: open }),
                    &config,
                    &credential
                )
                .await
                .err(),
            Some(expected)
        );
        assert!(state.auth_prepared.is_empty() && state.accounts.0.lock().unwrap().pins.is_empty());
    } else {
        let HarnessServiceResponseKind::AuthStatus { response, .. } = status.unwrap() else {
            panic!()
        };
        assert_eq!(response.custody, AuthCustodyMode::NativeManaged);
        assert_eq!(response.readiness, AuthReadiness::Ready);
        assert!(
            matches!(discovery.unwrap(), HarnessModelsResponseKind::Models{models,..} if models.iter().any(|m| m.model_id=="sonnet"))
        );
        check_open_and_recovery(&mut state, &config, &instance, &context, open).await;
    }
    std::fs::write(home.join("checked"), []).unwrap();
}

async fn reject_login(
    state: &mut PluginState,
    instance: &HarnessInstance,
    context: &crate::ProductInvocationContext,
    config: &InstanceConfig,
    credential: &InvocationCredential,
) {
    let login = bcode_harness_models::HarnessLoginRequest {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: "login".into(),
        instance: instance.clone(),
    };
    assert!(crate::prepare_handoff(context, login).is_err());
    let flow = || HarnessAuthRequest {
        flow_id: "flow".into(),
        method_id: "native-login".into(),
        input: None,
    };
    for kind in [
        HarnessRequestKind::AuthBegin { request: flow() },
        HarnessRequestKind::AuthContinue { request: flow() },
    ] {
        assert!(matches!(
            state
                .invoke(
                    &HarnessRequest {
                        schema_version: HARNESS_SCHEMA_VERSION,
                        request_id: "login".into(),
                        instance: instance.clone(),
                        kind
                    },
                    config,
                    credential
                )
                .await,
            Err(HarnessFailure::Unsupported | HarnessFailure::Policy)
        ));
    }
}

async fn check_open_and_recovery(
    state: &mut PluginState,
    config: &InstanceConfig,
    instance: &HarnessInstance,
    context: &crate::ProductInvocationContext,
    mut open: crate::HarnessOpenRequest,
) {
    let credential = InvocationCredential::read(context, config, instance).await;
    let selected = HarnessModelsRequest {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: "open".into(),
        instance: instance.clone(),
        kind: HarnessModelsRequestKind::OpenSelected {
            open: Box::new(open.clone()),
            selection: HarnessModelSelection {
                model_id: "sonnet".into(),
            },
        },
    };
    context.cancellation.cancel();
    assert!(
        state
            .invoke_models(&selected, config, &credential)
            .await
            .is_err()
    );
    assert!(state.accounts.0.lock().unwrap().pins.is_empty());
    let credential = InvocationCredential::none();
    let result = state
        .invoke_models(&selected, config, &credential)
        .await
        .unwrap();
    assert!(matches!(result, HarnessModelsResponseKind::Selected { .. }));
    assert_eq!(state.accounts.0.lock().unwrap().pins.len(), 1);
    for process in state.processes.values() {
        process.client.terminate();
        process.client.wait_reaped().await.unwrap();
    }

    open.generation += 1;
    open.resume = Some(bcode_harness_models::HarnessSessionBinding {
        schema_version: HARNESS_SCHEMA_VERSION,
        session_id: open.session_id.clone(),
        instance_id: instance.instance_id.clone(),
        native_session_id: open.session_id.clone(),
        native_version: config.exact_version.clone(),
        generation: open.generation,
    });
    crate::recovery::validate_resume(instance, &open, config).unwrap();
    let status = HarnessRequest {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: "recovery".into(),
        instance: instance.clone(),
        kind: HarnessRequestKind::AuthStatus { verify: false },
    };
    let HarnessServiceResponseKind::AuthStatus { response, .. } =
        state.invoke(&status, config, &credential).await.unwrap()
    else {
        panic!()
    };
    assert_eq!(response.readiness, AuthReadiness::Ready);
    assert_eq!(state.accounts.0.lock().unwrap().pins.len(), 1);
}
