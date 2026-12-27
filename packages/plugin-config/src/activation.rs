//! Explicit shared activation authority for every bcode plugin host.
//!
//! A host grants each selected plugin activation from one owned runtime scope.
//! The scope's lifecycle executor lives exactly as long as the loaded host
//! retains those activations, and is released when the host is dropped.
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    pin::Pin,
    sync::Arc,
};

/// Stack of every thread that polls plugin work: the daemon runtime's own, which plugin work
/// had when it ran on that runtime's threads.
const DRIVER_STACK_BYTES: usize = 8 * 1024 * 1024;

struct Driver {
    runtime: Option<tokio::runtime::Runtime>,
}
impl bcode_plugin::SharedLifecycleDriver for Driver {
    fn runtime_handle(&self) -> tokio::runtime::Handle {
        self.runtime
            .as_ref()
            .expect("serving lifecycle runtime")
            .handle()
            .clone()
    }

    fn run(&self, work: Pin<Box<dyn Future<Output = ()> + Send + '_>>) {
        // Synchronous plugin APIs may be entered from a Tokio worker. Poll only
        // on a dedicated scoped thread, never nest block_on on that worker.
        std::thread::scope(|scope| {
            let join = std::thread::Builder::new()
                .name("bcode-plugin-driver".to_owned())
                .stack_size(DRIVER_STACK_BYTES)
                .spawn_scoped(scope, || {
                    self.runtime
                        .as_ref()
                        .expect("serving lifecycle runtime")
                        .block_on(work);
                })
                .expect("plugin driver thread");
            if let Err(panic) = join.join() {
                std::panic::resume_unwind(panic);
            }
        });
    }
}
impl Drop for Driver {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            // Tokio runtime destruction may block; it cannot run on an active
            // async worker when the last selected-plugin observer disappears.
            std::thread::scope(|scope| {
                let _ = scope.spawn(move || drop(runtime)).join();
            });
        }
    }
}
struct Registrations;
impl bcode_plugin::SharedRegistrationOwner for Registrations {
    fn revoke_and_drain(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<(), bcode_plugin::PluginLoadError>> + Send + '_>> {
        // This startup adapter grants no mutable registration service. Bcode's
        // command/auth snapshots are published transactionally by PluginHost;
        // shared runtime scopes own callbacks and producer drainage.
        Box::pin(async { Ok(()) })
    }
}
struct Dispatch;
impl bmux_plugin_sdk::HostServiceDispatch for Dispatch {
    fn invoke(
        &self,
        _: &bmux_plugin_runtime::InvocationScope,
        _: bmux_plugin_sdk::HostServiceRequest<'_>,
    ) -> bmux_plugin_sdk::Result<Vec<u8>> {
        Err(bmux_plugin_sdk::PluginError::ServiceProtocol {
            details: "no invocation-bound product authority installed".to_string(),
        })
    }
}
struct Runtime {
    identity: bmux_plugin_runtime::PluginRuntimeScopeId,
    driver: Arc<Driver>,
}
impl Runtime {
    fn new() -> Self {
        Self {
            identity: bmux_plugin_runtime::PluginRuntimeScopeId::new(),
            driver: Arc::new(Driver {
                runtime: Some(
                    tokio::runtime::Builder::new_multi_thread()
                        .thread_stack_size(DRIVER_STACK_BYTES)
                        .enable_all()
                        .build()
                        .expect("shared plugin lifecycle runtime initialization"),
                ),
            }),
        }
    }
    // bmux shares these collections (Arc) in newer revisions and owns them in older ones;
    // `into` fits both, whichever the lock names.
    #[allow(clippy::useless_conversion)]
    fn activation(
        &self,
        plugin_id: &str,
        settings: &serde_json::Value,
        enabled: Vec<String>,
    ) -> bcode_plugin::SharedActivationContext {
        let config_dir = bcode_config::default_config_dir();
        let state_dir = bcode_config::default_state_dir();
        let path = |value: std::path::PathBuf| value.to_string_lossy().into_owned();
        let config_dir = path(config_dir);
        let state = path(state_dir.clone());
        bcode_plugin::SharedActivationContext {
            runtime: self.identity,
            native: bmux_plugin_sdk::NativeLifecycleContext {
                plugin_id: plugin_id.to_string(),
                required_capabilities: [].into(),
                provided_capabilities: [].into(),
                services: [].into(),
                available_capabilities: [].into(),
                enabled_plugins: enabled.into(),
                plugin_search_roots: bcode_plugin::default_plugin_roots()
                    .into_iter()
                    .map(path)
                    .collect(),
                registered_plugins: [].into(),
                host: bmux_plugin_sdk::HostMetadata {
                    product_name: "bcode".to_string(),
                    product_version: env!("CARGO_PKG_VERSION").to_string(),
                    plugin_api_version: bmux_plugin_sdk::CURRENT_PLUGIN_API_VERSION,
                    plugin_abi_version: bmux_plugin_sdk::CURRENT_PLUGIN_ABI_VERSION,
                },
                connection: bmux_plugin_sdk::HostConnectionInfo {
                    config_dir: config_dir.clone(),
                    config_dir_candidates: vec![config_dir],
                    runtime_dir: path(
                        state_dir
                            .join("runtime")
                            .join(bcode_ipc::daemon_namespace()),
                    ),
                    data_dir: state.clone(),
                    state_dir: state,
                },
                settings: serde_json::from_value::<bmux_plugin_sdk::toml::Value>(settings.clone())
                    .ok(),
                plugin_settings_map: std::collections::BTreeMap::default().into(),
                host_kernel_bridge: None,
                host_service_port: None,
                capabilities: bmux_plugin_sdk::definition::ActivationCapabilities::default(),
            },
            services: bmux_plugin_sdk::definition::PluginHostServices::new(|_| {
                Err(bmux_plugin_sdk::PluginError::ServiceProtocol {
                    details: "activation has no invocation authority".to_string(),
                })
            }),
            dispatch: Arc::new(Dispatch),
            concurrency: bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent,
            progress_limits: bcode_plugin_sdk::TransientProgressLimits::default(),
            driver: self.driver.clone(),
            registrations: Arc::new(Registrations),
        }
    }
}

/// Grant selected plugins activation authority from one new shared runtime scope.
///
/// Every selected plugin in `plugin_ids` is bound. Supplied activation contexts are
/// preserved; unselected plugins receive no configuration entry from this call.
/// [`load_plugin_host`] rejects activations from different scopes, so preserved
/// contexts cannot be loaded together with ones newly bound here.
///
/// # Panics
/// Panics if a plugin is selected and the scope's Tokio runtime cannot be created.
#[must_use]
pub fn bind_shared_plugin_activations(
    selection: &bcode_plugin::PluginSelection,
    plugin_ids: impl IntoIterator<Item = String>,
    mut configs: BTreeMap<String, bcode_plugin::ResolvedPluginConfig>,
) -> BTreeMap<String, bcode_plugin::ResolvedPluginConfig> {
    let enabled = plugin_ids
        .into_iter()
        .filter(|id| selection.is_enabled(id))
        .collect::<BTreeSet<_>>();
    if enabled.is_empty() {
        return configs;
    }
    let runtime = Runtime::new();
    let enabled_list = enabled.iter().cloned().collect::<Vec<_>>();
    for id in enabled {
        let config = configs.remove(&id).unwrap_or_default();
        let config = if config.shared_activation.is_some() {
            config
        } else {
            let activation = runtime.activation(&id, &config.config, enabled_list.clone());
            config.with_shared_activation(activation)
        };
        configs.insert(id, config);
    }
    configs
}

/// Load a plugin host whose selected plugins share one owned activation scope.
///
/// Of the supplied discovered plugins and static registrations, the selected ones are
/// loaded, with activation authority from one owned shared runtime scope (see
/// [`bind_shared_plugin_activations`]). A static registration takes precedence over a
/// discovered plugin with the same ID. Default plugin roots are not consulted; pass
/// [`bcode_plugin::discover_plugins`] to include them.
///
/// # Errors
/// Returns manifest, selection, activation or load failures, including activations
/// (supplied in `configs` or bound by this call) from different runtime scopes.
///
/// # Panics
/// Panics if a plugin is selected and the scope's Tokio runtime cannot be created.
pub fn load_plugin_host(
    selection: &bcode_plugin::PluginSelection,
    discovered: Vec<bcode_plugin::RegisteredPlugin>,
    static_plugins: &[bcode_plugin::StaticBundledPlugin],
    configs: BTreeMap<String, bcode_plugin::ResolvedPluginConfig>,
) -> Result<bcode_plugin::PluginHost, bcode_plugin::PluginLoadError> {
    let ids = bcode_plugin::static_bundled_plugin_ids(static_plugins)?
        .into_iter()
        .chain(discovered.iter().map(|plugin| plugin.manifest.id.clone()));
    let configs = bind_shared_plugin_activations(selection, ids, configs);
    bcode_plugin::PluginHost::load_discovered_with_static_bundled_and_config(
        selection,
        discovered,
        static_plugins,
        configs,
    )
}

/// [`load_plugin_host`] for a plugin runtime host with normal executors.
///
/// # Errors
/// Returns manifest, selection, activation or load failures.
///
/// # Panics
/// Panics as [`load_plugin_host`] does, and if a loaded plugin declares exclusive
/// concurrency and this is called outside a Tokio runtime.
pub fn load_plugin_runtime_host(
    selection: &bcode_plugin::PluginSelection,
    discovered: Vec<bcode_plugin::RegisteredPlugin>,
    static_plugins: &[bcode_plugin::StaticBundledPlugin],
    configs: BTreeMap<String, bcode_plugin::ResolvedPluginConfig>,
) -> Result<bcode_plugin::PluginRuntimeHost, bcode_plugin::PluginLoadError> {
    load_plugin_host(selection, discovered, static_plugins, configs)
        .map(|host| bcode_plugin::PluginRuntimeHost::from(host).with_selection(selection.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_hello_plugin::contract::client::{EchoEndpoint, EchoRequest};

    const HELLO_MANIFEST: &str = include_str!("../../../examples/hello-plugin/bcode-plugin.toml");

    fn hello() -> bcode_plugin::StaticBundledPlugin {
        bcode_plugin::StaticBundledPlugin::from_definition(
            HELLO_MANIFEST,
            bcode_hello_plugin::plugin_definition,
        )
    }

    fn echo(host: &bcode_plugin::PluginHost) -> String {
        host.invoke_endpoint::<EchoEndpoint>(
            "example.hello",
            &EchoRequest {
                message: "ping".to_owned(),
            },
        )
        .expect("activated hello serves")
    }

    /// The real packaged hello backend's installed plugin root (BMUX's packaged layout).
    fn hello_backend_root() -> std::path::PathBuf {
        let root = std::path::PathBuf::from(
            std::env::var_os("BCODE_HELLO_BACKEND_PLUGIN_ROOT").expect(
                "BCODE_HELLO_BACKEND_PLUGIN_ROOT selects the installed hello backend; package it with `python3 scripts/package-plugin-fixtures.py` (cargo nextest runs it)",
            ),
        );
        assert!(root.is_absolute() && root.is_dir());
        root
    }

    /// Plugin work has the daemon runtime's stack wherever the driver polls it.
    #[test]
    fn driven_work_has_the_daemon_runtimes_stack() {
        use bcode_plugin::SharedLifecycleDriver as _;
        // The large stack frame is what the test is about.
        #[allow(clippy::large_stack_arrays)]
        #[inline(never)]
        fn use_half_the_stack() -> usize {
            let frame = [1_u8; DRIVER_STACK_BYTES / 2];
            // By reference: an unoptimized build would copy an array passed by value.
            std::hint::black_box(&frame)
                .iter()
                .map(|byte| usize::from(*byte))
                .sum()
        }
        let runtime = Runtime::new();
        let mut used = (0, 0);
        runtime.driver.run(Box::pin(async {
            let spawned = tokio::spawn(async { use_half_the_stack() }).await;
            used = (use_half_the_stack(), spawned.expect("spawned work"));
        }));
        assert_eq!(used, (DRIVER_STACK_BYTES / 2, DRIVER_STACK_BYTES / 2));
    }

    #[test]
    fn static_registration_activates_from_an_owned_scope_released_with_the_host() {
        let selection = bcode_plugin::PluginSelection::all_enabled();
        let configs = bind_shared_plugin_activations(
            &selection,
            ["example.hello".to_owned()],
            BTreeMap::new(),
        );
        let driver = Arc::downgrade(
            &configs["example.hello"]
                .shared_activation
                .as_ref()
                .expect("selected plugin receives activation")
                .driver,
        );
        let mut host = load_plugin_host(&selection, Vec::new(), &[hello()], configs).unwrap();
        assert_eq!(echo(&host), "ping");
        assert!(
            driver.upgrade().is_some(),
            "the host owns its runtime scope"
        );
        host.deactivate_all().unwrap();
        drop(host);
        assert!(
            driver.upgrade().is_none(),
            "the runtime scope is released when its host shuts down"
        );
    }

    #[test]
    fn discovered_native_artifact_receives_activation_authority() {
        let discovered = bcode_plugin::discover_plugins_in_roots(&[hello_backend_root()]).unwrap();
        let mut host = load_plugin_host(
            &bcode_plugin::PluginSelection::all_enabled(),
            discovered,
            &[],
            BTreeMap::new(),
        )
        .expect("discovered native plugin loads with explicit activation");
        assert_eq!(echo(&host), "ping");
        host.deactivate_all().unwrap();
    }

    #[test]
    fn binding_preserves_supplied_activation_and_skips_unselected_plugins() {
        let selection = bcode_plugin::PluginSelection {
            mode: bcode_plugin::PluginSelectionMode::Explicit,
            enabled: BTreeSet::from(["a".to_owned(), "b".to_owned()]),
            disabled: BTreeSet::new(),
        };
        let supplied =
            bind_shared_plugin_activations(&selection, ["a".to_owned()], BTreeMap::new());
        let supplied_runtime = supplied["a"].shared_activation.as_ref().unwrap().runtime;
        let bound = bind_shared_plugin_activations(
            &selection,
            ["a", "b", "unselected"].map(str::to_owned),
            supplied,
        );
        assert_eq!(
            bound["a"].shared_activation.as_ref().unwrap().runtime,
            supplied_runtime
        );
        let b = bound["b"].shared_activation.as_ref().unwrap();
        assert_eq!(b.native.enabled_plugins[..], ["a", "b"]);
        assert!(!bound.contains_key("unselected"));
    }
}
