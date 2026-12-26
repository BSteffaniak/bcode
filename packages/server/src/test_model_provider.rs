//! Model providers whose turns a test serves, declared like any product plugin.

use bcode_fake_provider_plugin::FakeProviderPlugin;
use bcode_model::contract::v1::ModelProvider;
use bcode_model::{ModelTurnRequest, ProviderTurnEvent, RunTurnResponse};
use bmux_plugin_sdk::ServiceCancellation;
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink;

/// Assert that `request` turns caching off, also for a model that caches on its own.
///
/// The request must go to a model that declares explicit cache points, and say so: an adapter
/// opts out of the model's own caching only then.
pub fn assert_caching_is_off(request: &ModelTurnRequest) {
    assert_eq!(request.prompt_cache, bcode_model::PromptCacheHints::off());
    let capabilities = request
        .metadata
        .get(bcode_prompt_cache::planning::MODEL_CACHE_CAPABILITIES_METADATA_KEY)
        .expect("the request names what the model can cache");
    assert!(
        capabilities.contains("explicit_cache_points"),
        "{capabilities}"
    );
}

pub type TurnEvents = TypedServiceEventSink<ProviderTurnEvent>;

/// A test's turns, over a fake provider that answers every other operation.
pub trait TurnFixture: Default + Send + Sync + 'static {
    /// The product manifest declaring `model-provider/v1`.
    const MANIFEST: &'static str;

    /// Change what the fake provider claims about its models.
    fn adjust_models(_: &mut bcode_model::ModelList) {}

    fn run_turn(
        &self,
        fake: &FakeProviderPlugin,
        cx: &Call,
        request: ModelTurnRequest,
        events: TurnEvents,
        cancellation: ServiceCancellation,
    ) -> impl Future<Output = author::Result<RunTurnResponse>> + Send;
}

/// The bundled registration of a provider serving `T`'s turns.
pub fn bundled<T: TurnFixture>() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(T::MANIFEST, || {
        declared::<FixtureProvider<T>>(T::MANIFEST)
    })
}

/// The definition of the provider `P`, which serves `model-provider/v1` alone.
pub fn declared<P: Plugin + Default>(
    manifest: &str,
) -> bcode_plugin_sdk::definition::PluginDefinition {
    const SERVICES: &[bmux_plugin_sdk::ServiceInterfaceDescriptor] =
        &[bcode_model::contract::SERVICE_DESCRIPTOR];
    bcode_plugin_sdk::definition::declared_plugin_definition::<P>(
        manifest,
        SERVICES,
        &[bcode_model::bpdl::SERVICE_PACKAGES],
    )
    .expect("fixture definition")
}

#[derive(Default)]
struct FixtureProvider<T> {
    turns: T,
    fake: FakeProviderPlugin,
}

impl<T: TurnFixture> Plugin for FixtureProvider<T> {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn ModelProvider>();
    }

    async fn deactivate(&self, cx: &mut author::Deactivation) -> author::Result<()> {
        self.fake.deactivate(cx).await
    }
}

/// Answer every `model-provider/v1` operation except `run_turn` with the fake provider in
/// `$fake`, and pass its models through `$adjust` when given.
macro_rules! delegate_to_fake_provider {
    ($fake:ident) => {
        crate::test_model_provider::delegate_to_fake_provider!($fake, |_| {});
    };
    ($fake:ident, $adjust:expr) => {
        async fn capabilities(
            &self,
            cx: &bmux_plugin_sdk::author::Call,
            request: bcode_model::ProviderCapabilitiesRequest,
        ) -> bmux_plugin_sdk::author::Result<bcode_model::ProviderCapabilities> {
            self.$fake.capabilities(cx, request).await
        }

        async fn models(
            &self,
            cx: &bmux_plugin_sdk::author::Call,
            request: bcode_model::ModelListRequest,
        ) -> bmux_plugin_sdk::author::Result<bcode_model::ModelList> {
            let adjust: fn(&mut bcode_model::ModelList) = $adjust;
            let mut models =
                bcode_model::contract::v1::ModelProvider::models(&self.$fake, cx, request).await?;
            adjust(&mut models);
            Ok(models)
        }

        async fn validate_config(
            &self,
            cx: &bmux_plugin_sdk::author::Call,
            request: bcode_model::ValidateConfigRequest,
        ) -> bmux_plugin_sdk::author::Result<bcode_model::ValidateConfigResponse> {
            self.$fake.validate_config(cx, request).await
        }

        async fn context_management_capabilities(
            &self,
            cx: &bmux_plugin_sdk::author::Call,
            request: bcode_model::ContextManagementCapabilitiesRequest,
        ) -> bmux_plugin_sdk::author::Result<bcode_model::ContextManagementCapabilities> {
            self.$fake
                .context_management_capabilities(cx, request)
                .await
        }

        bcode_plugin_sdk::unsupported_model_operations!(
            startup_readiness,
            startup_recommendation,
            startup_model_choices,
            history_capabilities,
            list_history_page,
            load_history_snapshot,
            compact_context,
            verify_image_upload,
            verify_model,
            native_web_search,
            auth_usage,
            auth_prime,
            auth_reset_credits,
            auth_reset_credit_consume,
            normalize_usage,
        );
    };
}
pub(crate) use delegate_to_fake_provider;

impl<T: TurnFixture> ModelProvider for FixtureProvider<T> {
    async fn run_turn(
        &self,
        cx: &Call,
        request: ModelTurnRequest,
        events: TurnEvents,
        cancellation: ServiceCancellation,
    ) -> author::Result<RunTurnResponse> {
        self.turns
            .run_turn(&self.fake, cx, request, events, cancellation)
            .await
    }

    delegate_to_fake_provider!(fake, T::adjust_models);
}
