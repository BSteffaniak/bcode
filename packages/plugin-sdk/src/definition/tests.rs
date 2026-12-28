use super::*;
use crate::ServiceOutcome;

const MANIFEST: &str = "id = \"bcode.adapter-test\"\nversion = \"1.0.0\"\n";

/// A plugin that only has a frontend.
#[derive(Default)]
struct Author;
impl bmux_plugin_sdk::author::Plugin for Author {
    fn declare(_: &mut bmux_plugin_sdk::author::Declarations<Self>) {}
}

fn with_frontend(frontend: ProductRegistrations) -> PluginDefinition {
    declared_plugin_definition_with_frontend::<Author>(MANIFEST, &[], &[], frontend).unwrap()
}

fn frontend_instance(frontend: ProductRegistrations) -> Arc<dyn PluginInstance> {
    let mut scope = scope("00000000-0000-0000-0000-000000000009");
    scope.role = ComponentRole::Frontend;
    with_frontend(frontend).create(scope).unwrap()
}

fn scope(instance: &str) -> PluginCreateContext {
    serde_json::from_value(serde_json::json!({
        "runtime_scope": "00000000-0000-0000-0000-000000000001",
        "instance": instance,
        "role": "backend"
    }))
    .unwrap()
}
fn provider(instance: &dyn PluginInstance) -> Option<Arc<dyn BcodePluginService>> {
    let mut registry = TypedServiceRegistry::default();
    instance.register_typed_services(&mut registry).unwrap();
    Some(
        registry
            .get(
                &bmux_plugin_sdk::HostScope::new("bcode.product").unwrap(),
                bmux_plugin_sdk::ServiceKind::Command,
                PRODUCT_SERVICE_INTERFACE,
            )?
            .provider_as_trait::<dyn BcodePluginService>()
            .unwrap(),
    )
}

#[test]
fn shared_cancellation_remains_live_and_wait_observes_remote_cancel() {
    let shared = bmux_plugin_sdk::ServiceCancellation::new();
    let product = ServiceCancellation::from_shared(shared.clone());
    assert!(!product.is_cancelled());
    shared.cancel();
    assert!(product.wait_cancelled(std::time::Duration::from_secs(1)));
    let shared = bmux_plugin_sdk::ServiceCancellation::new();
    ServiceCancellation::from_shared(shared.clone()).cancel();
    assert!(shared.is_cancelled());
}

#[test]
fn portable_dispatch_without_bound_product_host_fails_closed() {
    let call = bmux_plugin_sdk::author::Call::from_invocation(PluginCallContext {
        invocation_id: bmux_plugin_sdk::PluginInvocationId::new(),
        cancellation: bmux_plugin_sdk::ServiceCancellation::new(),
        host_services: None,
        callback_execution: None,
    });
    assert!(product_invocation(&call).is_err());
}

#[tokio::test]
#[allow(clippy::result_large_err)] // Shared SDK host callback fixes its external error type.
async fn an_invocation_has_its_hosts_settings_services_and_cancellation() {
    use bcode_tool::admission::read_admission::ReadSelection;
    use bcode_tool::admission::read_admission::client::{SelectEndpoint, SelectRequest};
    let services = bmux_plugin_sdk::definition::PluginHostServices::new(|request| {
        assert_eq!(
            request.interface,
            invocation_host::settings_contract::INTERFACE_ID_STR
        );
        assert!(invocation_host::is_settings_request(request.payload));
        invocation_host::settings_response(&ProductInvocationSettings {
            config: PluginConfigContext {
                config: serde_json::json!({"selected": true}),
                ..PluginConfigContext::default()
            },
            transient_progress_limits: TransientProgressLimits::default(),
        })
    })
    .with_async(|request| {
        Box::pin(async move {
            assert_eq!(
                request.interface,
                invocation_host::nested_contract::INTERFACE_ID_STR
            );
            invocation_host::response_frame(&ServiceOutcome::answer::<SelectEndpoint>(
                &ReadSelection { readable: vec![] },
            ))
        })
    });
    let cancellation = bmux_plugin_sdk::ServiceCancellation::new();
    let call = bmux_plugin_sdk::author::Call::from_invocation(PluginCallContext {
        invocation_id: bmux_plugin_sdk::PluginInvocationId::new(),
        cancellation: cancellation.clone(),
        host_services: Some(services),
        callback_execution: None,
    });
    let invocation = product_invocation(&call).unwrap();
    assert_eq!(invocation.config.config["selected"], true);
    let request = SelectRequest { paths: vec![] };
    let answer = invocation.host.invoke::<SelectEndpoint>(&request).await;
    assert_eq!(answer.unwrap().readable, Vec::<bool>::new());
    cancellation.cancel();
    assert!(invocation.cancellation.is_cancelled());
    assert_eq!(
        invocation.host.invoke::<SelectEndpoint>(&request).await,
        Err(nested_service::NestedServiceError::Cancelled)
    );
}

fn cli() -> crate::StaticCliRegistration {
    crate::StaticCliRegistration {
        command: || clap::Command::new("example"),
        requires_daemon: |_| false,
        invoke: |_| Box::pin(async { Ok(crate::StaticCliOutcome::default()) }),
        invoke_with_execution: None,
    }
}

#[test]
fn actual_cli_registration_is_component_scoped() {
    let definition = with_frontend(ProductRegistrations::default().with_cli(cli()));
    let backend = definition
        .create(scope("00000000-0000-0000-0000-000000000002"))
        .unwrap();
    assert!(provider(backend.as_ref()).is_none());
    let mut frontend_scope = scope("00000000-0000-0000-0000-000000000003");
    frontend_scope.role = ComponentRole::Frontend;
    let frontend = definition.create(frontend_scope).unwrap();
    let frontend = provider(frontend.as_ref()).unwrap();
    assert!(frontend.cli_registration().is_some());
}

#[test]
fn attached_cli_discovery_and_classification_use_author_parser() {
    use crate::cli_extension::{
        CLASSIFY, DESCRIBE, INVOKE, classify_contract, decode_response_frame, describe_contract,
        invoke_contract, request_frame,
    };
    let instance = frontend_instance(ProductRegistrations::default().with_cli(cli()));
    let call = || PluginCallContext {
        invocation_id: bmux_plugin_sdk::PluginInvocationId::new(),
        cancellation: bmux_plugin_sdk::ServiceCancellation::new(),
        host_services: None,
        callback_execution: None,
    };
    let mut describe = instance.extension(
        call(),
        DESCRIBE.to_owned(),
        request_frame::<describe_contract::client::DescribeEndpoint>(&()).unwrap(),
    );
    let mut task = std::task::Context::from_waker(std::task::Waker::noop());
    let std::task::Poll::Ready(result) = describe.as_mut().poll(&mut task) else {
        panic!("inert discovery must be ready");
    };
    let descriptor =
        decode_response_frame::<describe_contract::client::DescribeEndpoint>(&result.unwrap())
            .unwrap();
    assert_eq!(descriptor.unwrap().name, "example");
    let argv = classify_contract::ArgvRequest {
        arguments: Vec::new(),
    };
    let mut classify = instance.extension(
        call(),
        CLASSIFY.to_owned(),
        request_frame::<classify_contract::client::ClassifyEndpoint>(
            &classify_contract::client::ClassifyRequest {
                request: argv.clone(),
            },
        )
        .unwrap(),
    );
    let std::task::Poll::Ready(result) = classify.as_mut().poll(&mut task) else {
        panic!("classification must be ready");
    };
    let classification =
        decode_response_frame::<classify_contract::client::ClassifyEndpoint>(&result.unwrap())
            .unwrap();
    assert!(!classification.requires_daemon);
    // The legacy print handler must never be substituted for structured output.
    let mut invoke = instance.extension(
        call(),
        INVOKE.to_owned(),
        request_frame::<invoke_contract::client::InvokeEndpoint>(
            &invoke_contract::client::InvokeRequest { request: argv },
        )
        .unwrap(),
    );
    let std::task::Poll::Ready(result) = invoke.as_mut().poll(&mut task) else {
        panic!("missing handler must fail immediately");
    };
    assert!(result.is_err());
    let contracts = instance.registration_contracts().unwrap();
    assert!(
        contracts
            .iter()
            .any(|contract| contract.interface == DESCRIBE)
    );
    assert!(
        !contracts
            .iter()
            .any(|contract| contract.interface == INVOKE)
    );
}

mod manifest_macro {
    use super::*;
    crate::declared_plugin!(
        Author,
        manifest = r#"
id = "bcode.manifest-macro"
version = "1.2.3"
[[services]]
interface_id = "bcode.example/v2"
class = "service"
"#,
        provides = [],
        frontend = ProductRegistrations::default().with_cli(super::cli()),
    );
}

#[test]
fn manifest_macro_derives_metadata_and_keeps_frontend_registrations() {
    let definition = manifest_macro::plugin_definition();
    assert_eq!(definition.metadata.plugin_id, "bcode.manifest-macro");
    assert_eq!(definition.metadata.version, "1.2.3");
    assert!(
        definition
            .metadata
            .contracts
            .iter()
            .any(|contract| contract.interface_id == "bcode.example/v2" && contract.major == 2)
    );
    assert!(definition.metadata.roles.contains(&ComponentRole::Frontend));
    let mut frontend = scope("00000000-0000-0000-0000-000000000004");
    frontend.role = ComponentRole::Frontend;
    let instance = definition.create(frontend).unwrap();
    assert!(
        provider(instance.as_ref())
            .unwrap()
            .cli_registration()
            .is_some()
    );
    assert!(
        definition
            .create(scope("00000000-0000-0000-0000-000000000005"))
            .is_ok()
    );
}

#[cfg(feature = "tui")]
#[test]
fn frontend_factory_automatically_installs_scoped_portable_extension() {
    let registrations =
        ProductRegistrations::default().with_frontend(crate::tui::PluginTuiRegistry::default);
    let definition = with_frontend(registrations.clone());
    let backend = scope("00000000-0000-0000-0000-000000000010");
    assert!(
        !registrations
            .instance_extensions(&backend)
            .contains_key(crate::tui::portable::TUI_FRONTEND_CONTRACT)
    );
    let backend_contracts = definition
        .create(backend.clone())
        .unwrap()
        .registration_contracts()
        .unwrap();
    assert!(!backend_contracts.iter().any(|entry| entry.interface
        == crate::tui::portable::TUI_FRONTEND_CONTRACT
        || entry.interface == bmux_plugin::surface::embedded::EMBEDDED_SURFACE_CONTRACT_ID));
    let mut frontend = backend;
    frontend.role = ComponentRole::Frontend;
    let a = registrations.instance_extensions(&frontend);
    let b = registrations.instance_extensions(&frontend);
    assert!(!Arc::ptr_eq(
        &a[crate::tui::portable::TUI_FRONTEND_CONTRACT],
        &b[crate::tui::portable::TUI_FRONTEND_CONTRACT]
    ));
    let instance = definition.create(frontend).unwrap();
    let contracts = instance.registration_contracts().unwrap();
    assert!(
        !contracts
            .iter()
            .any(|entry| entry.interface == "bcode.tui.frontend/v1")
    );
    assert_eq!(
        contracts
            .iter()
            .filter(|entry| entry.interface == crate::tui::portable::TUI_FRONTEND_CONTRACT)
            .count(),
        1
    );
    assert!(contracts.iter().any(|entry| entry.interface
        == crate::tui::portable::TUI_FRONTEND_CONTRACT
        && entry.version == crate::tui::portable::TUI_FRONTEND_VERSION));
    assert!(contracts.iter().any(|entry| entry.interface
        == bmux_plugin::surface::embedded::EMBEDDED_SURFACE_CONTRACT_ID
        && entry.version == bmux_plugin::surface::embedded::EMBEDDED_SURFACE_VERSION));
}

#[cfg(feature = "tui")]
#[test]
fn selected_descriptor_advertises_frontend_contract_from_declared_factory() {
    // Registration discovery must not depend on populating the runtime extension
    // map first. This is the descriptor queried by actual native selection.
    let instance = frontend_instance(
        ProductRegistrations::default().with_frontend(crate::tui::PluginTuiRegistry::default),
    );
    let call = PluginCallContext {
        invocation_id: bmux_plugin_sdk::PluginInvocationId::new(),
        cancellation: bmux_plugin_sdk::ServiceCancellation::new(),
        host_services: None,
        callback_execution: None,
    };
    let mut descriptor = instance.extension(
        call,
        extensions::PRODUCT_EXTENSIONS_CONTRACT.to_owned(),
        Vec::new(),
    );
    let mut task = std::task::Context::from_waker(std::task::Waker::noop());
    let std::task::Poll::Ready(reply) = descriptor.as_mut().poll(&mut task) else {
        panic!("inert descriptor must be ready");
    };
    let reply: ProductExtensionDescriptor = serde_json::from_slice(&reply.unwrap()).unwrap();
    assert!(reply.contracts.iter().any(|entry| entry.interface
        == crate::tui::portable::TUI_FRONTEND_CONTRACT
        && entry.version == crate::tui::portable::TUI_FRONTEND_VERSION));
    assert!(reply.contracts.iter().any(|entry| entry.interface
        == bmux_plugin::surface::embedded::EMBEDDED_SURFACE_CONTRACT_ID
        && entry.version == bmux_plugin::surface::embedded::EMBEDDED_SURFACE_VERSION));
}
