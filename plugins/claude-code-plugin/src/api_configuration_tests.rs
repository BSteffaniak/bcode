//! Synthetic credential callback coverage; never opens a vault or native process.
use super::*;
use bcode_plugin_sdk::{
    NativeServiceContext, PluginConfigContext, PluginCredentialSelection, ServiceBridge,
    ServiceCancellation, ServiceRequest,
};
use std::sync::atomic::{AtomicBool, Ordering};

struct Grant {
    selection: PluginCredentialSelection,
    live: AtomicBool,
}

extern "C" fn credential_callback(
    input: *const u8,
    length: usize,
    output: *mut u8,
    capacity: usize,
    written: *mut usize,
    data: *mut std::ffi::c_void,
) -> i32 {
    if input.is_null() || output.is_null() || written.is_null() || data.is_null() {
        return bcode_plugin_sdk::SERVICE_BRIDGE_STATUS_FAILED;
    }
    // SAFETY: the test retains Grant and SDK-owned buffers for this synchronous call.
    let (grant, bytes) = unsafe {
        (
            &*data.cast::<Grant>(),
            std::slice::from_raw_parts(input, length),
        )
    };
    let Some(encoded) = bytes.strip_prefix(bcode_plugin_sdk::SENSITIVE_CREDENTIAL_PREFIX) else {
        return bcode_plugin_sdk::SERVICE_BRIDGE_STATUS_FAILED;
    };
    let Ok(selection) = serde_json::from_slice::<PluginCredentialSelection>(encoded) else {
        return bcode_plugin_sdk::SERVICE_BRIDGE_STATUS_FAILED;
    };
    if !grant.live.load(Ordering::SeqCst) || selection != grant.selection {
        return bcode_plugin_sdk::SERVICE_BRIDGE_STATUS_FAILED;
    }
    let secret = b"synthetic-api-material";
    if capacity < secret.len() {
        return bcode_plugin_sdk::SERVICE_BRIDGE_STATUS_FAILED;
    }
    // SAFETY: capacity was checked and written points to the SDK's live length variable.
    unsafe {
        std::ptr::copy_nonoverlapping(secret.as_ptr(), output, secret.len());
        *written = secret.len();
    }
    bcode_plugin_sdk::SERVICE_BRIDGE_STATUS_OK
}

fn instance() -> HarnessInstance {
    HarnessInstance {
        instance_id: "api-instance".into(),
        plugin_id: crate::PLUGIN_ID.into(),
        executable: "/isolated/claude".into(),
        config_namespace: "/isolated/config".into(),
        auth: bcode_harness_models::HarnessAuthBinding {
            provider_id: "claude-code".into(),
            profile: "selected-api".into(),
            credential_namespace: "vault:selected-api".into(),
            custody: HarnessAuthCustody::VaultManaged,
        },
    }
}

fn configured() -> InstanceConfig {
    serde_json::from_value(serde_json::json!({
        "executable":"/isolated/claude", "config_directory":"/isolated/config",
        "exact_version":"fixture", "setting_sources":[],
        "billing":{"route":"api_key", "provider_id":"claude-code",
            "profile":"selected-api", "credential_namespace":"vault:selected-api"}
    }))
    .expect("non-secret configuration")
}

fn context(grant: &Grant) -> NativeServiceContext {
    NativeServiceContext {
        plugin_id: crate::PLUGIN_ID.into(),
        request: ServiceRequest {
            interface_id: bcode_harness_models::contract::INTERFACE_ID_STR.into(),
            operation: "open".into(),
            payload: Vec::new(),
        },
        config: PluginConfigContext::default(),
        events: bcode_plugin_sdk::ServiceEventEmitter::default(),
        cancellation: ServiceCancellation::default(),
        bridge: ServiceBridge::new(
            Some(credential_callback),
            std::ptr::from_ref(grant).cast_mut().cast(),
            ServiceCancellation::default(),
        ),
        transient_progress_limits: bcode_plugin_sdk::TransientProgressLimits::default(),
    }
}

#[test]
fn exact_api_selection_and_revoked_or_cancelled_callback_fail_closed() {
    let config = configured();
    let instance = instance();
    let selection = config.credential_selection(&instance).unwrap().unwrap();
    let grant = Grant {
        selection: selection.clone(),
        live: AtomicBool::new(true),
    };
    let context = context(&grant);
    let secret = context.credential(&selection).unwrap();
    assert_eq!(secret.expose(), "synthetic-api-material");
    assert!(!format!("{secret:?}").contains("synthetic-api-material"));
    for field in 0..5 {
        let mut wrong = selection.clone();
        match field {
            0 => wrong.profile = "other".into(),
            1 => wrong.provider_id = "other".into(),
            2 => wrong.credential_namespace = "other".into(),
            3 => wrong.custody = HarnessAuthCustody::NativeManaged,
            _ => wrong.credential_id = "unrelated".into(),
        }
        assert!(context.credential(&wrong).is_err());
    }
    grant.live.store(false, Ordering::SeqCst);
    assert!(context.credential(&selection).is_err());
    grant.live.store(true, Ordering::SeqCst);
    context.cancellation.cancel();
    assert!(context.credential(&selection).is_err());
}

#[test]
fn selected_api_secret_enters_only_api_environment() {
    let config = configured();
    let instance = instance();
    let selection = config.credential_selection(&instance).unwrap().unwrap();
    let grant = Grant {
        selection: selection.clone(),
        live: AtomicBool::new(true),
    };
    let context = context(&grant);
    let credential = InvocationCredential::read(&context, &config, &instance);
    let mut options = LaunchOptions {
        executable: "/isolated/claude".into(),
        expected_version: "fixture".into(),
        cwd: "/isolated/work".into(),
        config_directory: "/isolated/config".into(),
        environment: NativeEnvironment::default(),
        billing_route: BillingRoute::ApiKey,
        settings: SettingsInheritance::ExplicitSources,
        setting_sources: Vec::new(),
        resume_session_id: None,
        append_system_prompt: None,
        settlement_support: SettlementSupport::Unknown,
        auth_support: NativeAuthSupport::Unknown,
        limits: Limits::default(),
    };
    InstanceConfig::inject_api_credential(&mut options, &credential, &selection).unwrap();
    assert_eq!(options.environment.0.len(), 1);
    assert_eq!(
        options.environment.0["ANTHROPIC_API_KEY"],
        "synthetic-api-material"
    );
    assert!(
        !serde_json::to_string(&context)
            .unwrap()
            .contains("synthetic-api-material")
    );
    assert!(!format!("{context:?}").contains("synthetic-api-material"));
    options.environment.0.clear();
    options.billing_route = BillingRoute::NativeAccount;
    assert!(InstanceConfig::inject_api_credential(&mut options, &credential, &selection).is_err());
    assert!(options.environment.0.is_empty());
}

#[tokio::test]
async fn api_inspection_is_nonsecret_and_does_not_require_credential_readiness() {
    let instance = instance();
    let request = bcode_harness_models::HarnessRequest {
        schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
        request_id: "inspect".into(),
        instance,
        kind: bcode_harness_models::HarnessRequestKind::Inspect,
    };
    assert!(!crate::launches_native_process(&request.kind));
    let kind = crate::PluginState::default()
        .invoke(&request, &configured(), &InvocationCredential::none())
        .await
        .expect("inspection");
    assert!(matches!(
        &kind,
        bcode_harness_models::HarnessServiceResponseKind::Inspection { .. }
    ));
}

#[test]
fn a_delivered_credential_serves_only_its_own_selection_and_a_live_call() {
    let config = configured();
    let instance = instance();
    let selection = config.credential_selection(&instance).unwrap().unwrap();
    let grant = Grant {
        selection: selection.clone(),
        live: AtomicBool::new(true),
    };
    let context = context(&grant);
    let delivered = InvocationCredential::read(&context, &config, &instance);
    assert!(delivered.for_selection(&selection).is_ok());
    let mut other = selection.clone();
    other.profile = "other".into();
    assert!(delivered.for_selection(&other).is_err());
    assert!(
        InvocationCredential::none()
            .for_selection(&selection)
            .is_err()
    );
    // Cancelled while the operation waited its turn: nothing is launched with the secret.
    context.cancellation.cancel();
    assert!(delivered.for_selection(&selection).is_err());
    grant.live.store(false, Ordering::SeqCst);
    let context = self::context(&grant);
    let denied = InvocationCredential::read(&context, &config, &instance);
    assert_eq!(
        denied.for_selection(&selection).unwrap_err(),
        HarnessFailure::Authentication
    );
}

#[test]
fn api_configuration_rejects_selection_mismatch_and_missing_host_grant() {
    let config = configured();
    let instance = instance();
    assert!(config.credential_selection(&instance).unwrap().is_some());
    for field in 0..6 {
        let mut wrong = instance.clone();
        match field {
            0 => wrong.auth.profile = "other".into(),
            1 => wrong.auth.provider_id = "other".into(),
            2 => wrong.auth.credential_namespace = "other".into(),
            3 => wrong.auth.custody = HarnessAuthCustody::NativeManaged,
            4 => wrong.auth.custody = HarnessAuthCustody::External,
            _ => wrong.instance_id = "other".into(),
        }
        if field == 5 {
            // Configuration selection is keyed by instance ID in the plugin service;
            // the sensitive host callback must independently reject a different ID.
            let mut selection = config.credential_selection(&instance).unwrap().unwrap();
            selection.instance_id = wrong.instance_id;
            let grant = Grant {
                selection: config.credential_selection(&instance).unwrap().unwrap(),
                live: AtomicBool::new(true),
            };
            assert!(context(&grant).credential(&selection).is_err());
        } else {
            assert!(config.credential_selection(&wrong).is_err());
        }
    }
    // The old semantic map must not satisfy the sensitive accessor.
    let selection = config.credential_selection(&instance).unwrap().unwrap();
    let denied = Grant {
        selection: selection.clone(),
        live: AtomicBool::new(false),
    };
    let mut missing = context(&denied);
    missing.bridge = ServiceBridge::default();
    missing.config.secrets.insert(
        format!("{}/claude-code/api_key", crate::PLUGIN_ID),
        "unrelated-secret".into(),
    );
    assert!(missing.credential(&selection).is_err());
    assert!(
        config
            .options(&instance, "/isolated/work".into(), None)
            .is_err()
    );
}

#[test]
fn native_billing_takes_the_environment_unless_told_not_to() {
    use serde_json::json;
    let environment =
        |billing: serde_json::Value| match serde_json::from_value::<super::ApiBilling>(billing) {
            Ok(super::ApiBilling::Native { environment }) => Some(environment),
            _ => None,
        };
    assert_eq!(environment(json!({"route":"native"})), Some(true));
    assert_eq!(
        environment(json!({"route":"native","environment":false})),
        Some(false)
    );
    assert_eq!(environment(json!({"route":"native","key":"x"})), None);
    let settled = |settings: serde_json::Value| {
        let config: super::Config = serde_json::from_value(settings).unwrap();
        let instance = config.settled().instances.remove("i").unwrap();
        matches!(
            instance.billing,
            super::ApiBilling::Native { environment: true }
        )
    };
    let instances =
        json!({"i": {"executable": "/c", "config_directory": "/d", "exact_version": "1"}});
    assert!(settled(json!({"instances": instances})));
    assert!(!settled(
        json!({"environment_sign_in": false, "instances": instances})
    ));
}

#[test]
fn open_options_carry_bcode_context_for_new_and_resumed_processes() {
    let config = configured();
    let instance = instance();
    let selection = config.credential_selection(&instance).unwrap().unwrap();
    let grant = Grant {
        selection,
        live: AtomicBool::new(true),
    };
    let context = context(&grant);
    let credential = InvocationCredential::read(&context, &config, &instance);
    let mut open = bcode_harness_models::HarnessOpenRequest {
        open_id: "open".into(),
        session_id: "062eb7ca-1970-4e5c-9f2e-43121a388b11".into(),
        generation: 1,
        working_directory: "/isolated/work".into(),
        resume: None,
        parent_assistance: None,
        bridged_tools: Vec::new(),
        context: None,
    };
    let plain = config.open_options(&instance, &open, &credential).unwrap();
    assert_eq!(plain.append_system_prompt, None);
    open.context = Some(bcode_harness_models::HarnessContext {
        text: "Use pages for diagrams.".into(),
    });
    let fresh = config.open_options(&instance, &open, &credential).unwrap();
    assert_eq!(
        fresh.append_system_prompt.as_deref(),
        Some("Use pages for diagrams.")
    );
    open.generation = 2;
    open.resume = Some(bcode_harness_models::HarnessSessionBinding {
        schema_version: 1,
        session_id: open.session_id.clone(),
        instance_id: instance.instance_id.clone(),
        native_session_id: "0f6a3a52-5b8c-4b67-9c1e-3d2f9a1b7c11".into(),
        native_version: "fixture".into(),
        generation: 2,
    });
    let resumed = config.open_options(&instance, &open, &credential).unwrap();
    assert_eq!(
        resumed.resume_session_id.as_deref(),
        Some("0f6a3a52-5b8c-4b67-9c1e-3d2f9a1b7c11")
    );
    assert_eq!(
        resumed.append_system_prompt.as_deref(),
        Some("Use pages for diagrams.")
    );
}
