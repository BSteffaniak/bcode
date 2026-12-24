use super::*;
use bcode_harness_models::configuration_contract::client::PrepareRequest;
use bcode_harness_models::registrations_contract::client::{ResolveEndpoint, ResolveRequest};
use bcode_harness_models::{
    HarnessAuthCustody, HarnessPrepareCandidateRequest, HarnessPrepareCandidateResponse,
    RegistrationResolveRequest,
};
use bcode_plugin_sdk::{PluginConfigContext, ServiceCancellation};
use serde_json::{Value, json};

fn settings() -> Value {
    json!({
        "enabled": true,
        "default_instance": "primary",
        "instances": {
            "primary": {
                "enabled": true,
                "instance": {
                    "instance_id": "primary",
                    "plugin_id": "example.native",
                    "executable": "/opt/example/native",
                    "config_namespace": "/example/config",
                    "auth": {
                        "provider_id": "example",
                        "profile": "native",
                        "credential_namespace": "/example/config",
                        "custody": "native_managed"
                    }
                }
            }
        }
    })
}

fn primary() -> HarnessInstance {
    serde_json::from_value(settings()["instances"]["primary"]["instance"].clone()).unwrap()
}

pub(super) fn context(config: Value, request: ServiceRequest) -> NativeServiceContext {
    NativeServiceContext {
        plugin_id: crate::PLUGIN_ID.into(),
        request,
        config: PluginConfigContext {
            config,
            // Neither host credentials nor redacted display configuration is catalog input.
            secrets: BTreeMap::from([("unrelated/secret".into(), "never-return-this".into())]),
            ..PluginConfigContext::default()
        },
        events: ServiceEventEmitter::default(),
        cancellation: ServiceCancellation::default(),
        bridge: ServiceBridge::default(),
        transient_progress_limits: TransientProgressLimits::default(),
    }
}

/// A raw request to the configuration interface, for payloads that are not frames.
fn raw(operation: &str, payload: Vec<u8>) -> ServiceRequest {
    ServiceRequest {
        interface_id: configuration_contract::INTERFACE_ID_STR.to_owned(),
        operation: operation.to_owned(),
        payload,
    }
}

// Exercise actual service dispatch with no bridge installed: resolution cannot require a
// provider call, native process, credential read, or session mutation.
fn dispatch(config: Value, request: ServiceRequest) -> ServiceResponse {
    crate::HarnessPlugin.invoke_service(context(config, request))
}

/// Call `$endpoint` with `$request` under `$config`, returning its decoded response.
macro_rules! call {
    ($endpoint:ty, $config:expr, $request:expr) => {{
        let response = dispatch(
            $config,
            bcode_plugin_sdk::endpoint_request::<$endpoint>(&$request).unwrap(),
        );
        bcode_plugin_sdk::decode_endpoint_response::<$endpoint>(&response).unwrap()
    }};
}

type PrepareResult = Result<HarnessPreparedInstance, Failure>;

fn prepare_selection(config: Value, selection: HarnessInstanceSelection) -> PrepareResult {
    call!(PrepareEndpoint, config, PrepareRequest { selection })
}

fn catalog_of(config: Value) -> Result<HarnessInstanceCatalog, Failure> {
    call!(CatalogEndpoint, config, ())
}

fn native_setup_request() -> HarnessNativeSetupRequest {
    let instance = primary();
    let candidate = bcode_harness_models::HarnessInstallationCandidate {
        plugin_id: instance.plugin_id.clone(),
        executable: bcode_harness_models::HarnessCandidateExecutableIdentity {
            invocation_path: None,
            canonical_path: instance.executable.clone(),
            byte_len: 12,
            modified_unix_nanos: Some(10),
            file_key: None,
        },
        native_version: "exact-version".into(),
        config_namespace: instance.config_namespace.clone(),
        custody: instance.auth.custody,
        readiness: bcode_harness_models::HarnessCandidateReadiness::ExistingNativeLogin,
        sign_in: None,
    };
    let request = HarnessPrepareCandidateRequest {
        schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
        request_id: "prepare-exact".into(),
        instance_id: instance.instance_id.clone(),
        candidate: candidate.clone(),
    };
    let native = bcode_harness_models::HarnessPreparedCandidate {
        candidate,
        instance,
        adapter_settings: json!({"native_owned": "opaque-setting"}),
    };
    let response = HarnessPrepareCandidateResponse {
        schema_version: request.schema_version,
        request_id: request.request_id.clone(),
        plugin_id: native.instance.plugin_id.clone(),
        kind: HarnessPrepareCandidateResponseKind::Prepared {
            response: Box::new(native),
        },
    };
    HarnessNativeSetupRequest {
        request,
        response,
        adapter_configuration: json!({"instances": {"other": {"keep": true}}, "unrelated": true}),
        make_default: true,
    }
}

fn prepare_native(
    config: Value,
    request: HarnessNativeSetupRequest,
) -> Result<HarnessNativeSetup, Failure> {
    call!(
        PrepareSetupEndpoint,
        config,
        PrepareSetupRequest { request }
    )
}

#[test]
fn native_setup_rejects_uncorrelated_disabled_and_oversized_proposals() {
    let mut uncorrelated = native_setup_request();
    uncorrelated.response.request_id = "other".into();
    assert_eq!(
        prepare_native(json!({}), uncorrelated),
        Err(Failure::InvalidRequest)
    );
    let mut oversized =
        bcode_plugin_sdk::endpoint_request::<PrepareSetupEndpoint>(&PrepareSetupRequest {
            request: native_setup_request(),
        })
        .unwrap();
    oversized.payload.resize(MAX_CONFIG_BYTES + 1, b' ');
    assert!(dispatch(json!({}), oversized).error.is_some());
    // Adapter settings may use the configuration budget, not the small control budget.
    let mut large = native_setup_request();
    large.adapter_configuration["preserved"] = json!("x".repeat(MAX_REQUEST_BYTES + 1));
    assert!(prepare_native(json!({}), large).is_ok());
    let mut disabled = native_setup_request();
    disabled.adapter_configuration["enabled"] = json!(false);
    assert_eq!(prepare_native(json!({}), disabled), Err(Failure::Disabled));
}

#[test]
fn native_setup_combines_exact_proposals() {
    let setup = native_setup_request();
    let HarnessPrepareCandidateResponseKind::Prepared { response: native } = &setup.response.kind
    else {
        panic!("fixture must contain a prepared proposal");
    };
    let native = native.as_ref().clone();
    let prepared = prepare_native(json!({}), setup).unwrap();
    assert_eq!(prepared.native, native);
    assert_eq!(
        prepared.adapter_configuration["instances"]["other"],
        json!({"keep": true})
    );
    assert_eq!(
        prepared.adapter_configuration["instances"]["primary"],
        native.adapter_settings
    );
    assert_eq!(
        prepared.harness.configuration["default_instance"],
        json!("primary")
    );
    assert_eq!(prepared.harness.prepared.instance, native.instance);
}

#[test]
fn native_setup_refuses_a_preparation_that_prepared_nothing() {
    let mut failed = native_setup_request();
    failed.response.kind = HarnessPrepareCandidateResponseKind::Failure {
        response: bcode_harness_models::HarnessFailure::Unavailable,
    };
    assert_eq!(
        prepare_native(json!({}), failed),
        Err(Failure::CandidateUnavailable)
    );
}

#[test]
fn setup_prepares_an_explicit_candidate_without_mutation_or_default_inference() {
    let instance = primary();
    let setup = prepare_instance_setup(&json!({}), &instance, false).unwrap();
    assert_eq!(
        setup.prepared.selection,
        HarnessInstanceSelection::Instance {
            instance_id: "primary".into()
        }
    );
    assert!(setup.configuration.get("default_instance").is_none());
    assert_eq!(
        setup.configuration["instances"]["primary"]["instance"],
        serde_json::to_value(&instance).unwrap()
    );
    // The returned settings feed the existing catalog/prepare path, not a parallel resolver.
    let catalog = catalog_of(setup.configuration).unwrap();
    assert_eq!(catalog.instances["primary"], setup.prepared.instance);
    assert!(catalog.default_instance.is_none());
}

#[test]
fn setup_preserves_other_instances_and_requires_explicit_default_consent() {
    let config = settings();
    let mut instance = primary();
    instance.instance_id = "secondary".into();
    for make_default in [false, true] {
        let setup = prepare_instance_setup(&config, &instance, make_default).unwrap();
        assert_eq!(
            setup.configuration["instances"]["primary"],
            config["instances"]["primary"]
        );
        assert_eq!(
            setup.configuration["default_instance"],
            json!(if make_default { "secondary" } else { "primary" })
        );
    }
}

#[test]
fn setup_rejects_overwrites_and_disabled_configuration() {
    let config = settings();
    let mut changed = primary();
    changed.auth.profile = "different-account".into();
    assert_eq!(
        prepare_instance_setup(&config, &changed, true).map(drop),
        Err(Failure::InstanceConflict)
    );
    let mut disabled = config;
    disabled["enabled"] = json!(false);
    assert_eq!(
        prepare_instance_setup(&disabled, &primary(), true).map(drop),
        Err(Failure::Disabled)
    );
    let mut invalid = primary();
    invalid.executable = String::new();
    assert_eq!(
        prepare_instance_setup(&json!({}), &invalid, true).map(drop),
        Err(Failure::InvalidRequest)
    );
}

#[test]
fn catalog_and_explicit_default_return_the_exact_non_secret_instance() {
    let response = dispatch(
        settings(),
        bcode_plugin_sdk::endpoint_request::<CatalogEndpoint>(&()).unwrap(),
    );
    assert!(
        !String::from_utf8_lossy(&response.payload).contains("never-return-this"),
        "host credentials never enter the catalog"
    );
    let catalog = bcode_plugin_sdk::decode_endpoint_response::<CatalogEndpoint>(&response)
        .unwrap()
        .unwrap();
    assert_eq!(catalog.default_instance.as_deref(), Some("primary"));
    assert_eq!(catalog.instances.len(), 1);
    let prepared = prepare_selection(settings(), HarnessInstanceSelection::Default).unwrap();
    assert_eq!(prepared.selection, HarnessInstanceSelection::Default);
    assert_eq!(prepared.instance, catalog.instances["primary"]);
}

#[test]
fn exact_selection_never_falls_back_to_default_or_only_entry() {
    let missing = HarnessInstanceSelection::Instance {
        instance_id: "missing".into(),
    };
    assert_eq!(
        prepare_selection(settings(), missing),
        Err(Failure::InstanceUnavailable)
    );
    let mut config = settings();
    config.as_object_mut().unwrap().remove("default_instance");
    assert_eq!(
        prepare_selection(config.clone(), HarnessInstanceSelection::Default),
        Err(Failure::InstanceUnavailable)
    );
    let exact = HarnessInstanceSelection::Instance {
        instance_id: "primary".into(),
    };
    assert_eq!(
        prepare_selection(config, exact)
            .unwrap()
            .instance
            .instance_id,
        "primary"
    );
}

#[test]
fn invalid_disabled_and_mismatched_configuration_fails_closed() {
    for (pointer, value, failure) in [
        ("/enabled", json!(false), Failure::Disabled),
        (
            "/instances/primary/instance/instance_id",
            json!("other"),
            Failure::InvalidConfiguration,
        ),
        (
            "/instances/primary/instance/executable",
            json!(""),
            Failure::InvalidConfiguration,
        ),
        (
            "/instances/primary/enabled",
            json!(false),
            Failure::InvalidConfiguration,
        ),
        (
            "/default_instance",
            json!("missing"),
            Failure::InvalidConfiguration,
        ),
    ] {
        let mut config = settings();
        *config.pointer_mut(pointer).unwrap() = value;
        assert_eq!(catalog_of(config), Err(failure));
    }
    let mut config = settings();
    config.as_object_mut().unwrap().remove("default_instance");
    config["instances"]["primary"]["enabled"] = json!(false);
    let exact = HarnessInstanceSelection::Instance {
        instance_id: "primary".into(),
    };
    assert_eq!(
        prepare_selection(config, exact),
        Err(Failure::InstanceUnavailable)
    );
}

#[test]
fn malformed_and_secret_bearing_settings_never_escape() {
    let mut config = settings();
    config["instances"]["primary"]["instance"]["auth"]["api_key"] = json!("private-value");
    for config in [config, json!({"enabled": true, "instances": []})] {
        let response = dispatch(
            config,
            bcode_plugin_sdk::endpoint_request::<CatalogEndpoint>(&()).unwrap(),
        );
        assert!(!String::from_utf8_lossy(&response.payload).contains("private-value"));
        assert_eq!(
            bcode_plugin_sdk::decode_endpoint_response::<CatalogEndpoint>(&response).unwrap(),
            Err(Failure::InvalidConfiguration)
        );
    }
}

#[test]
fn absent_configuration_is_unconfigured_rather_than_invalid() {
    for config in [Value::Null, json!({})] {
        assert_eq!(catalog_of(config.clone()), Err(Failure::Disabled));
        assert_eq!(
            prepare_selection(config, HarnessInstanceSelection::Default),
            Err(Failure::Disabled)
        );
    }
}

#[test]
fn explicit_reference_overrides_default_without_changing_auth_custody() {
    let mut config = settings();
    let mut secondary = config["instances"]["primary"].clone();
    secondary["instance"]["instance_id"] = json!("secondary");
    secondary["instance"]["auth"]["profile"] = json!("api");
    secondary["instance"]["auth"]["custody"] = json!("vault_managed");
    config["instances"]["secondary"] = secondary;
    let selection = HarnessInstanceSelection::Instance {
        instance_id: "secondary".into(),
    };
    let prepared = prepare_selection(config, selection).unwrap();
    assert_eq!(prepared.instance.instance_id, "secondary");
    assert_eq!(prepared.instance.auth.profile, "api");
    assert_eq!(
        prepared.instance.auth.custody,
        HarnessAuthCustody::VaultManaged
    );
}

#[test]
fn oversized_configuration_and_wrong_context_are_not_discovered() {
    let mut config = settings();
    config["instances"]["primary"]["instance"]["executable"] = json!("x".repeat(MAX_CONFIG_BYTES));
    assert_eq!(catalog_of(config), Err(Failure::InvalidConfiguration));
    let mut ctx = context(
        settings(),
        bcode_plugin_sdk::endpoint_request::<CatalogEndpoint>(&()).unwrap(),
    );
    ctx.plugin_id = "other.plugin".into();
    assert_eq!(
        crate::HarnessPlugin.invoke_service(ctx).error.unwrap().code,
        "invalid_context"
    );
}

#[test]
fn requests_that_are_not_the_contracts_frames_are_rejected() {
    for payload in [
        json!({}),
        json!({"selection": {"kind": "automatic"}}),
        json!({"selection": {"kind": "default"}, "credential": "private"}),
    ] {
        let request = raw(
            configuration_contract::OP_PREPARE.as_str(),
            serde_json::to_vec(&payload).unwrap(),
        );
        assert_eq!(
            dispatch(settings(), request).error.unwrap().code,
            "invalid_request"
        );
    }
    let oversized = raw(
        configuration_contract::OP_PREPARE.as_str(),
        vec![b' '; MAX_REQUEST_BYTES + 1],
    );
    assert_eq!(
        dispatch(settings(), oversized).error.unwrap().code,
        "invalid_request"
    );
    let mut other_version = bcode_plugin_sdk::endpoint_request::<CatalogEndpoint>(&()).unwrap();
    other_version.interface_id = "harness-configuration/v2".into();
    assert_eq!(
        dispatch(settings(), other_version).error.unwrap().code,
        "unsupported_operation"
    );
}

#[test]
fn registration_resolution_accepts_configuration_payload_not_small_control_budget() {
    let adapter = json!({"preserved": "x".repeat(MAX_REQUEST_BYTES + 1)});
    let resolved: Result<bcode_harness_models::RegistrationResolution, _> = call!(
        ResolveEndpoint,
        json!({}),
        ResolveRequest {
            request: RegistrationResolveRequest {
                adapter_configurations: BTreeMap::from([(
                    "example.native".into(),
                    adapter.clone()
                )]),
            },
        }
    );
    assert_eq!(resolved.unwrap().configurations["example.native"], adapter);
    let mut oversized = bcode_plugin_sdk::endpoint_request::<ResolveEndpoint>(&ResolveRequest {
        request: RegistrationResolveRequest {
            adapter_configurations: BTreeMap::new(),
        },
    })
    .unwrap();
    oversized.payload.resize(MAX_CONFIG_BYTES + 1, b' ');
    assert!(dispatch(json!({}), oversized).error.is_some());
}
