//! Definitions of the plugins tests declare on the shared author API.

/// The definition of the plugin type `$plugin`, described by `$manifest` and serving the listed
/// contracts: each one's generated descriptor and its crate's `SERVICE_PACKAGES`.
macro_rules! fixture_definition {
    ($plugin:ty, $manifest:expr, [$(($descriptor:expr, $packages:expr)),* $(,)?]) => {{
        static SERVICES: &[bmux_plugin_sdk::ServiceInterfaceDescriptor] = &[$($descriptor),*];
        static PACKAGES: &[&str] = &[$($packages),*];
        bcode_plugin_sdk::definition::declared_plugin_definition::<$plugin>(
            $manifest, SERVICES, PACKAGES,
        )
        .expect("fixture definition")
    }};
}

/// Answers one raw service call.
pub type RawAnswer = fn(
    bmux_plugin_sdk::definition::PluginCallContext,
    &bmux_plugin_sdk::NativeServiceContext,
) -> bmux_plugin_sdk::definition::PluginFuture<
    'static,
    bmux_plugin_sdk::author::Result<bmux_plugin_sdk::ServiceResponse>,
>;

struct RawPlugin(RawAnswer);

impl bmux_plugin_sdk::definition::PluginInstance for RawPlugin {
    fn invoke(
        &self,
        call: bmux_plugin_sdk::definition::PluginCallContext,
        context: bmux_plugin_sdk::NativeServiceContext,
    ) -> bmux_plugin_sdk::definition::PluginFuture<
        '_,
        bmux_plugin_sdk::author::Result<bmux_plugin_sdk::ServiceResponse>,
    > {
        self.0(call, &context)
    }
}

/// The definition of a plugin that answers every service of `manifest` with `answer`'s raw
/// response: an answer no generated provider gives (a foreign or damaged one), or an interface
/// without a contract.
pub fn raw_definition(
    manifest: &str,
    answer: RawAnswer,
) -> bcode_plugin_sdk::definition::PluginDefinition {
    #[derive(Default)]
    struct Undeclared;
    impl bmux_plugin_sdk::author::Plugin for Undeclared {
        fn declare(_: &mut bmux_plugin_sdk::author::Declarations<Self>) {}
    }
    let undeclared =
        bcode_plugin_sdk::definition::declared_plugin_definition::<Undeclared>(manifest, &[], &[])
            .expect("raw fixture manifest");
    bcode_plugin_sdk::definition::PluginDefinition::new(undeclared.metadata, move |_| {
        Ok(std::sync::Arc::new(RawPlugin(answer))
            as std::sync::Arc<
                dyn bmux_plugin_sdk::definition::PluginInstance,
            >)
    })
}

/// Ends when `cancellation`, the call's own, is cancelled.
pub async fn cancelled(cancellation: Option<&bmux_plugin_sdk::ServiceCancellation>) {
    let waiter = cancellation
        .expect("a cancellable host invocation")
        .waiter();
    std::future::poll_fn(|cx| waiter.poll_cancelled(cx)).await;
}
