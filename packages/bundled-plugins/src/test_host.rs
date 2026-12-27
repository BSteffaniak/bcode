//! Explicit test host for the production shared-factory selection path.
use std::{collections::BTreeMap, future::Future, pin::Pin, sync::Arc};

/// Drives plugin work off the calling thread, as the production driver does, so a test sees what
/// a plugin loses with its caller's thread.
struct Driver(tokio::runtime::Runtime);
impl bcode_plugin::SharedLifecycleDriver for Driver {
    fn runtime_handle(&self) -> tokio::runtime::Handle {
        self.0.handle().clone()
    }

    fn run(&self, work: Pin<Box<dyn Future<Output = ()> + Send + '_>>) {
        std::thread::scope(|scope| {
            scope
                .spawn(|| self.0.block_on(work))
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        });
    }
}
struct Registrations;
impl bcode_plugin::SharedRegistrationOwner for Registrations {
    fn revoke_and_drain(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<(), bcode_plugin::PluginLoadError>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
}
struct Dispatch;
impl bmux_plugin_sdk::HostServiceDispatch for Dispatch {
    fn invoke(
        &self,
        _: &bmux_plugin_runtime::InvocationScope,
        request: bmux_plugin_sdk::HostServiceRequest<'_>,
    ) -> bmux_plugin_sdk::Result<Vec<u8>> {
        invocation_settings(&request)
    }
}

fn invocation_settings(
    request: &bmux_plugin_sdk::HostServiceRequest<'_>,
) -> bmux_plugin_sdk::Result<Vec<u8>> {
    use bcode_plugin_sdk::definition::invocation_host;
    if request.capability == invocation_host::CAPABILITY
        && request.kind == bmux_plugin_sdk::ServiceKind::Command
        && request.interface == invocation_host::settings_contract::INTERFACE_ID_STR
        && request.operation == invocation_host::settings_contract::OP_READ.as_str()
        && invocation_host::is_settings_request(request.payload)
    {
        return invocation_host::settings_response(
            &bcode_plugin_sdk::definition::ProductInvocationSettings {
                config: bcode_plugin_sdk::PluginConfigContext::default(),
                transient_progress_limits: bcode_plugin_sdk::TransientProgressLimits::default(),
            },
        )
        .map_err(|error| bmux_plugin_sdk::PluginError::ServiceProtocol {
            details: error.to_string(),
        });
    }
    Err(bmux_plugin_sdk::PluginError::ServiceProtocol {
        details: "bundled test denies undeclared host service".into(),
    })
}

// bmux shares these collections (Arc) in newer revisions and owns them in older ones;
// `into` fits both, whichever the lock names.
#[allow(clippy::useless_conversion)]
pub fn load_selected(
    selected: &[(
        bcode_plugin::PluginManifest,
        bcode_plugin::StaticBundledPlugin,
    )],
) -> Result<bcode_plugin::PluginHost, bcode_plugin::PluginLoadError> {
    let bundles: Vec<_> = selected
        .iter()
        .map(|(_, registration)| *registration)
        .collect();
    let runtime = bmux_plugin_runtime::PluginRuntimeScopeId::new();
    let enabled: Vec<_> = selected
        .iter()
        .map(|(manifest, _)| manifest.id.clone())
        .collect();
    let driver = Arc::new(Driver(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("bundled test lifecycle runtime"),
    ));
    let mut configs = BTreeMap::new();
    for (manifest, _) in selected {
        let path = std::env::temp_dir()
            .join("bcode-bundled-shared-tests")
            .to_string_lossy()
            .into_owned();
        let activation = bcode_plugin::SharedActivationContext {
            runtime,
            native: bmux_plugin_sdk::NativeLifecycleContext {
                plugin_id: manifest.id.clone(),
                required_capabilities: [].into(),
                provided_capabilities: [].into(),
                services: [].into(),
                available_capabilities: [].into(),
                enabled_plugins: enabled.clone().into(),
                plugin_search_roots: [].into(),
                registered_plugins: [].into(),
                host: bmux_plugin_sdk::HostMetadata {
                    product_name: "bcode".into(),
                    product_version: "test".into(),
                    plugin_api_version: bmux_plugin_sdk::CURRENT_PLUGIN_API_VERSION,
                    plugin_abi_version: bmux_plugin_sdk::CURRENT_PLUGIN_ABI_VERSION,
                },
                connection: bmux_plugin_sdk::HostConnectionInfo {
                    config_dir: path.clone(),
                    config_dir_candidates: vec![path.clone()],
                    runtime_dir: path.clone(),
                    data_dir: path.clone(),
                    state_dir: path,
                },
                settings: None,
                plugin_settings_map: BTreeMap::new().into(),
                host_kernel_bridge: None,
                host_service_port: None,
                capabilities: bmux_plugin_sdk::definition::ActivationCapabilities::default(),
            },
            services: bmux_plugin_sdk::definition::PluginHostServices::new(|request| {
                invocation_settings(&request)
            }),
            dispatch: Arc::new(Dispatch),
            concurrency: bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent,
            progress_limits: bcode_plugin_sdk::TransientProgressLimits::default(),
            driver: driver.clone(),
            registrations: Arc::new(Registrations),
        };
        configs.insert(
            manifest.id.clone(),
            bcode_plugin::ResolvedPluginConfig::default().with_shared_activation(activation),
        );
    }
    bcode_plugin::PluginHost::load_discovered_with_static_bundled_and_config(
        &bcode_plugin::PluginSelection {
            mode: bcode_plugin::PluginSelectionMode::Explicit,
            enabled: enabled.into_iter().collect(),
            disabled: std::collections::BTreeSet::default(),
        },
        Vec::new(),
        &bundles,
        configs,
    )
}
