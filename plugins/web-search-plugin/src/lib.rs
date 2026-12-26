//! Bundled Bcode plugin that provides the `web.search`, `web.fetch`, `web.status` and
//! `web.inspect` tools.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

mod reader_policy;
mod redaction;
#[cfg(feature = "frontend")]
mod web_search_tui;

#[path = "providers/exa.rs"]
pub(crate) mod exa;

use bcode_model::{NativeWebSearchRequest, NativeWebSearchResponse};
use bcode_model_provider_runtime::RetainedRuntime;
use bcode_plugin_sdk::PluginCredentialError;
use bcode_plugin_sdk::activation;
use bcode_plugin_sdk::prelude::*;
use bcode_provider_auth_models::{
    AUTH_PROVIDER_CONTRIBUTION_SCHEMA_VERSION, AuthMethodContribution, AuthProviderContribution,
    AuthSecretField, AuthSecretValidation,
};
use bcode_tool::{
    ToolArtifact, ToolDefinition, ToolInvocationLifecycleEvent, ToolInvocationLifecycleStage,
    ToolInvocationRequest, ToolInvocationResponse, ToolInvocationResult,
    ToolInvocationServiceRequest, ToolInvocationServiceResolution, ToolList,
};
use bcode_tool_runtime::{ProcessExecutionRequest, ProcessTermination, ToolExecutionRuntime};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use redaction::Redactor;
use reqwest::Client;
use reqwest::header::HeaderValue;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::env;
use std::time::Duration;
use thiserror::Error;

const DEFAULT_TIMEOUT_MS: u64 = 15_000;
/// Rendering starts a browser, which takes much longer than a request.
const DEFAULT_RENDER_TIMEOUT_MS: u64 = 60_000;
const DEFAULT_MAX_RESULTS: usize = 8;
const DEFAULT_FETCH_MAX_BYTES: usize = 256 * 1024;
const MAX_FETCH_BYTES: usize = 2 * 1024 * 1024;
const USER_AGENT: &str = concat!("Bcode/", env!("CARGO_PKG_VERSION"));
const WEB_SEARCH_PLUGIN_ID: &str = "bcode.web-search";
const EXA_PROVIDER_ID: &str = "exa";
const EXA_CREDENTIAL_ID: &str = "api_key";
const EXA_STORAGE_KEY: &str = "EXA_API_KEY";
const WEB_SEARCH_REQUEST_SCHEMA: &str = "bcode.web-search.search_request";
const WEB_FETCH_REQUEST_SCHEMA: &str = "bcode.web-search.fetch_request";
const WEB_STATUS_REQUEST_SCHEMA: &str = "bcode.web-search.status_request";
const WEB_INSPECT_REQUEST_SCHEMA: &str = "bcode.web-search.inspect_request";
const WEB_SEARCH_RESULTS_SCHEMA: &str = "bcode.web-search.search_results";
const WEB_FETCH_RESULT_SCHEMA: &str = "bcode.web-search.fetch_result";
const WEB_STATUS_SCHEMA: &str = "bcode.web-search.status";
const WEB_INSPECT_RESULT_SCHEMA: &str = "bcode.web-search.inspect_result";

#[derive(Clone)]
struct ProgressReporter {
    events: ServiceEventEmitter,
    tool_call_id: String,
    redactor: Redactor,
    sequence: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl ProgressReporter {
    fn new(events: ServiceEventEmitter, tool_call_id: String, redactor: Redactor) -> Self {
        Self {
            events,
            tool_call_id,
            redactor,
            sequence: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    fn emit(&self, message: impl AsRef<str>) {
        let message = self.redactor.text(message.as_ref());
        let sequence = self
            .sequence
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .saturating_add(1);
        let event = progress_lifecycle_event(&self.tool_call_id, sequence, message);
        if let Ok(payload) =
            bcode_tool::encode_tool_event(&bcode_tool::TypedToolEvent::Lifecycle(event))
        {
            self.events.emit(&payload);
        }
    }
}

fn progress_lifecycle_event(
    invocation_id: &str,
    sequence: u64,
    message: String,
) -> ToolInvocationLifecycleEvent {
    ToolInvocationLifecycleEvent {
        invocation_id: invocation_id.to_owned(),
        sequence,
        stage: ToolInvocationLifecycleStage::Progress,
        message: Some(message),
        metadata: serde_json::Value::Null,
    }
}

/// Plugin that serves the web tools and contributes authentication for the API-key search
/// providers. `web.search` is listed only when a search provider can be selected.
///
/// A non-rendered `web.fetch` also sends the URL to the third-party Jina reader (`r.jina.ai`) when
/// the direct request fails, returns status 401, 403 or 429, or yields under 200 bytes of text.
/// It does not do so for a local or private host, for a URL in which it recognises a secret, or when
/// the page redirected through such an address, nor when `web_search.fetch.reader_service` is
/// `false` or a non-empty `web_search.fetch.fallbacks` omits `jina_reader`. The result says when the reader was used.
///
/// A `web.fetch` with a `prompt` sends the page text to Gemini or Perplexity when either has an
/// API key, unless `provider` or, without one, `BCODE_WEB_FETCH_PROVIDER` is `none` or `content`.
#[derive(Default)]
pub struct WebSearchPlugin {
    runtime: RetainedRuntime,
    endpoints: Endpoints,
}

/// Where the services are reached. Only tests use others than the default ones.
#[derive(Debug, Clone)]
struct Endpoints {
    brave: String,
    tavily: String,
    exa: String,
    perplexity: String,
    gemini: String,
    serper: String,
    serpapi: String,
    duckduckgo: String,
    jina: String,
    /// Host names with the address they pretend to have and the server that answers for them.
    #[cfg(test)]
    hosts: BTreeMap<String, (std::net::IpAddr, std::net::SocketAddr)>,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            brave: "https://api.search.brave.com/res/v1/web/search".to_owned(),
            tavily: "https://api.tavily.com/search".to_owned(),
            exa: exa::SEARCH_ENDPOINT.to_owned(),
            perplexity: "https://api.perplexity.ai/chat/completions".to_owned(),
            gemini: "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.0-flash:generateContent"
                .to_owned(),
            serper: "https://google.serper.dev/search".to_owned(),
            serpapi: "https://serpapi.com/search.json".to_owned(),
            duckduckgo: "https://html.duckduckgo.com/html/".to_owned(),
            jina: "https://r.jina.ai/".to_owned(),
            #[cfg(test)]
            hosts: BTreeMap::new(),
        }
    }
}

impl Plugin for WebSearchPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn bcode_tool::contract::v2::Tool>()
            .extend::<activation::point::Point>();
    }

    async fn deactivate(&self, _cx: &mut author::Deactivation) -> author::Result<()> {
        self.runtime
            .release(Duration::from_secs(5))
            .await
            .map_err(|error| author::Error::failed(error.to_string()))
    }
}

/// The search providers' authentication, contributed when the plugin activates.
impl activation::point::Behavior for WebSearchPlugin {
    fn contributions(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<activation::ActivationContributions>> + Send {
        std::future::ready(activation::contributions(
            &[],
            &web_auth_provider_contributions(),
        ))
    }
}

/// The web tools. Each operation reads its settings and credentials from the call's product
/// context, with fallbacks to the process environment; searches and fetches run on the plugin's
/// own provider runtime and are awaited, never blocked on, from the host's executor.
impl bcode_tool::contract::v2::Tool for WebSearchPlugin {
    async fn list_tools(&self, cx: &Call) -> author::Result<ToolList> {
        let context = service_context(cx, ServiceEventEmitter::default())?;
        let credentials = ProviderCredentials::read(&context).await?;
        Ok(list_tools(&context.config, &credentials))
    }

    async fn prepare_tool(
        &self,
        cx: &Call,
        request: bcode_tool::ToolPreparationRequest,
    ) -> author::Result<bcode_tool::ToolPreparationResponse> {
        let context = service_context(cx, ServiceEventEmitter::default())?;
        let credentials = ProviderCredentials::read(&context).await?;
        prepare_web_tool(&request, &context.config, &credentials).map_err(author::Error::from)
    }

    async fn invoke_tool(
        &self,
        cx: &Call,
        request: ToolInvocationRequest,
        events: bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink<bcode_tool::ToolEvent>,
        _cancellation: bmux_plugin_sdk::ServiceCancellation,
    ) -> author::Result<ToolInvocationResponse> {
        let context = service_context(cx, ServiceEventEmitter::from_tool_events(events))?;
        let credentials = ProviderCredentials::read(&context).await?;
        Ok(self.invoke_tool(&context, credentials, &request).await)
    }
}

/// The product service context of the tool operation `cx` serves.
fn service_context(cx: &Call, events: ServiceEventEmitter) -> author::Result<NativeServiceContext> {
    tool_service::invocation_context(cx, WEB_SEARCH_PLUGIN_ID, events)
}

const WEB_API_KEY_PROVIDERS: &[(&str, &str, &[&str])] = &[
    (
        "brave",
        "Brave Search",
        &["BCODE_WEB_SEARCH_API_KEY", "BRAVE_SEARCH_API_KEY"],
    ),
    ("tavily", "Tavily", &["TAVILY_API_KEY"]),
    (
        "perplexity",
        "Perplexity",
        &["PERPLEXITY_API_KEY", "PPLX_API_KEY"],
    ),
    ("gemini", "Gemini", &["GEMINI_API_KEY", "GOOGLE_API_KEY"]),
    ("serper", "Serper", &["SERPER_API_KEY"]),
    ("serpapi", "SerpAPI", &["SERPAPI_API_KEY"]),
];

fn web_auth_provider_contributions() -> Vec<AuthProviderContribution> {
    let mut providers = vec![exa_auth_provider_contribution()];
    for &(provider_id, display_name, names) in WEB_API_KEY_PROVIDERS {
        providers.push(AuthProviderContribution {
            external_sources: Vec::new(),
            schema_version: AUTH_PROVIDER_CONTRIBUTION_SCHEMA_VERSION,
            provider_id: provider_id.to_owned(),
            display_name: display_name.to_owned(),
            methods: vec![AuthMethodContribution::SecretFields {
                method_id: "api_key".to_owned(),
                display_name: "API key".to_owned(),
                fields: vec![AuthSecretField {
                    credential_id: "api_key".to_owned(),
                    storage_key: names[0].to_owned(),
                    prompt: format!("{display_name} API key"),
                    optional: false,
                    validation: AuthSecretValidation {
                        min_bytes: Some(1),
                        max_bytes: Some(512),
                        required_prefix: None,
                    },
                    discovery_sources: names
                        .iter()
                        .map(
                            |name| bcode_provider_auth_models::AuthCredentialSource::Environment {
                                name: (*name).to_owned(),
                            },
                        )
                        .collect(),
                    invocation_env: names.iter().map(|name| (*name).to_owned()).collect(),
                }],
                supports_verification: false,
                supports_revocation: false,
            }],
        });
    }
    providers
}

fn exa_auth_provider_contribution() -> AuthProviderContribution {
    AuthProviderContribution {
        external_sources: Vec::new(),
        schema_version: AUTH_PROVIDER_CONTRIBUTION_SCHEMA_VERSION,
        provider_id: EXA_PROVIDER_ID.to_owned(),
        display_name: "Exa".to_owned(),
        methods: vec![AuthMethodContribution::SecretFields {
            method_id: "api_key".to_owned(),
            display_name: "API key".to_owned(),
            fields: vec![AuthSecretField {
                invocation_env: vec!["EXA_API_KEY".to_owned()],
                discovery_sources: vec![
                    bcode_provider_auth_models::AuthCredentialSource::Environment {
                        name: "EXA_API_KEY".to_owned(),
                    },
                ],
                credential_id: EXA_CREDENTIAL_ID.to_owned(),
                storage_key: EXA_STORAGE_KEY.to_owned(),
                prompt: "Exa API key".to_owned(),
                optional: false,
                validation: AuthSecretValidation {
                    min_bytes: Some(1),
                    max_bytes: Some(512),
                    required_prefix: None,
                },
            }],
            supports_verification: false,
            supports_revocation: false,
        }],
    }
}

impl WebSearchPlugin {
    async fn invoke_tool(
        &self,
        context: &NativeServiceContext,
        credentials: ProviderCredentials,
        invocation: &ToolInvocationRequest,
    ) -> ToolInvocationResponse {
        if context.cancellation.is_cancelled() {
            return tool_error("web tool cancelled".to_string());
        }
        if let Some(schema) = web_request_schema(&invocation.name) {
            let mut presentation = PrimaryPresentationPublisher::with_limits_and_cancellation(
                context.events.clone(),
                &invocation.tool_call_id,
                WEB_SEARCH_PLUGIN_ID,
                schema,
                1,
                bcode_tool::ToolPresentationRetention::RetainLatest,
                context.transient_progress_limits,
                context.cancellation.clone(),
            );
            let _ = presentation.replace(&web_request_visual_payload(
                &invocation.name,
                &invocation.arguments,
            ));
        }
        let redactor = call_redactor(&context.config, &credentials);
        let response = match invocation.name.as_str() {
            "web.search" => {
                self.invoke_search(context, credentials, &redactor, invocation)
                    .await
            }
            "web.fetch" => {
                self.invoke_fetch(context, credentials, &redactor, invocation)
                    .await
            }
            "web.status" => invoke_status(&context.config, &credentials),
            "web.inspect" => invoke_inspect(invocation),
            name => tool_error(format!("unsupported web tool: {name}")),
        };
        redactor.response(response)
    }

    async fn invoke_search(
        &self,
        context: &NativeServiceContext,
        credentials: ProviderCredentials,
        redactor: &Redactor,
        invocation: &ToolInvocationRequest,
    ) -> ToolInvocationResponse {
        let request = match serde_json::from_value::<SearchRequest>(invocation.arguments.clone()) {
            Ok(request) => request,
            Err(error) => return tool_error(error.to_string()),
        };
        let plugin_config = match context.config.typed_or_default::<WebSearchConfig>() {
            Ok(config) => WebSearchConfig {
                endpoints: self.endpoints.clone(),
                ..config
            },
            Err(error) => return tool_error(error.to_string()),
        };
        let runtime = match self.runtime.get() {
            Ok(runtime) => runtime,
            Err(error) => return tool_error(format!("web runtime unavailable: {error}")),
        };
        let progress = ProgressReporter::new(
            context.events.clone(),
            invocation.tool_call_id.clone(),
            redactor.clone(),
        );
        progress.emit(format!("search: query {}", request.query));
        match runtime
            .execute(run_cancellable(
                search_async(
                    request,
                    plugin_config,
                    credentials,
                    Some(progress),
                    context.bridge.clone(),
                    invocation.tool_call_id.clone(),
                    invocation.preparation_descriptor.clone(),
                ),
                context.cancellation.clone(),
            ))
            .await
        {
            Ok(Ok(response)) => search_tool_response(&response, &invocation.tool_call_id),
            Ok(Err(error)) => tool_error(error.to_string()),
            Err(error) => tool_error(error.to_string()),
        }
    }

    async fn invoke_fetch(
        &self,
        context: &NativeServiceContext,
        credentials: ProviderCredentials,
        redactor: &Redactor,
        invocation: &ToolInvocationRequest,
    ) -> ToolInvocationResponse {
        let request = match serde_json::from_value::<FetchRequest>(invocation.arguments.clone()) {
            Ok(request) => request,
            Err(error) => return tool_error(error.to_string()),
        };
        let plugin_config = match context.config.typed_or_default::<WebSearchConfig>() {
            Ok(config) => WebSearchConfig {
                endpoints: self.endpoints.clone(),
                ..config
            },
            Err(error) => return tool_error(error.to_string()),
        };
        let runtime = match self.runtime.get() {
            Ok(runtime) => runtime,
            Err(error) => return tool_error(format!("web runtime unavailable: {error}")),
        };
        let progress = ProgressReporter::new(
            context.events.clone(),
            invocation.tool_call_id.clone(),
            redactor.clone(),
        );
        progress.emit(format!("fetch: requesting {}", request.url));
        match runtime
            .execute(run_cancellable(
                fetch_async(request, plugin_config, credentials, Some(progress)),
                context.cancellation.clone(),
            ))
            .await
        {
            Ok(Ok(response)) => json_tool_response_with_artifact(
                &response,
                &invocation.tool_call_id,
                "fetch",
                WEB_FETCH_RESULT_SCHEMA,
                "Fetched page",
            ),
            Ok(Err(error)) => tool_error(error.to_string()),
            Err(error) => tool_error(error.to_string()),
        }
    }
}

/// Every secret this call could have used, wherever it is configured.
fn call_redactor(
    config: &bcode_plugin_sdk::PluginConfigContext,
    credentials: &ProviderCredentials,
) -> Redactor {
    let mut secrets = credentials.keys.values().cloned().collect::<Vec<_>>();
    for provider in web_auth_provider_contributions() {
        for method in &provider.methods {
            if let AuthMethodContribution::SecretFields { fields, .. } = method {
                let names = fields.iter().flat_map(|field| &field.invocation_env);
                secrets.extend(names.filter_map(|name| env::var(name).ok()));
            }
        }
    }
    match config.typed_or_default::<WebSearchConfig>() {
        Ok(config) => secrets.extend(
            config
                .providers
                .all()
                .into_iter()
                .filter_map(|provider| provider.api_key.as_ref()?.resolve_legacy()),
        ),
        // A key written where a reference belongs makes the settings invalid, and the error
        // quotes it.
        Err(_) => collect_strings(&config.config["providers"], &mut secrets),
    }
    Redactor::new(secrets)
}

fn collect_strings(value: &serde_json::Value, strings: &mut Vec<String>) {
    match value {
        serde_json::Value::String(text) => strings.push(text.clone()),
        serde_json::Value::Array(values) => {
            for value in values {
                collect_strings(value, strings);
            }
        }
        serde_json::Value::Object(map) => {
            for value in map.values() {
                collect_strings(value, strings);
            }
        }
        _ => {}
    }
}

async fn run_cancellable<T>(
    future: impl std::future::Future<Output = Result<T, WebError>>,
    cancellation: bcode_plugin_sdk::ServiceCancellation,
) -> Result<T, WebError> {
    tokio::select! {
        result = future => result,
        () = wait_for_cancellation(cancellation) => Err(WebError::Cancelled),
    }
}

async fn wait_for_cancellation(cancellation: bcode_plugin_sdk::ServiceCancellation) {
    while !cancellation.is_cancelled() {
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

fn invoke_status(
    config: &bcode_plugin_sdk::PluginConfigContext,
    credentials: &ProviderCredentials,
) -> ToolInvocationResponse {
    let plugin_config = match config.typed_or_default::<WebSearchConfig>() {
        Ok(config) => config,
        Err(error) => return tool_error(error.to_string()),
    };
    json_tool_response_with_artifact(
        &status_response(&plugin_config, credentials),
        "web-status",
        "status",
        WEB_STATUS_SCHEMA,
        "Web capabilities",
    )
}

fn invoke_inspect(invocation: &ToolInvocationRequest) -> ToolInvocationResponse {
    let request = match serde_json::from_value::<InspectRequest>(invocation.arguments.clone()) {
        Ok(request) => request,
        Err(error) => return tool_error(error.to_string()),
    };
    match inspect_url(&request.url) {
        Ok(response) => json_tool_response_with_artifact(
            &response,
            &invocation.tool_call_id,
            "inspect",
            WEB_INSPECT_RESULT_SCHEMA,
            "URL inspection",
        ),
        Err(error) => tool_error(error.to_string()),
    }
}

#[derive(Debug, Clone, Deserialize)]
struct WebSearchConfig {
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    max_results: Option<usize>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default = "default_allow_best_effort_no_key")]
    allow_best_effort_no_key: bool,
    #[serde(default)]
    fetch: Option<WebFetchConfig>,
    #[serde(default)]
    model_native_available: bool,
    #[serde(default)]
    providers: WebSearchProviderConfig,
    #[serde(skip)]
    endpoints: Endpoints,
}

const fn default_allow_best_effort_no_key() -> bool {
    true
}

impl Default for WebSearchConfig {
    fn default() -> Self {
        Self {
            provider: None,
            max_results: None,
            timeout_ms: None,
            allow_best_effort_no_key: default_allow_best_effort_no_key(),
            fetch: None,
            model_native_available: false,
            providers: WebSearchProviderConfig::default(),
            endpoints: Endpoints::default(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
struct WebFetchConfig {
    #[serde(default)]
    max_bytes: Option<usize>,
    #[serde(default)]
    fallbacks: Vec<FetchFallback>,
    /// Whether a page that cannot be read well may be read through a third-party reader service.
    #[serde(default)]
    reader_service: Option<bool>,
    #[serde(default)]
    rendered: Option<RenderedFetchConfig>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum FetchFallback {
    Plain,
    JinaReader,
    RenderedCommand,
}

impl FetchFallback {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::JinaReader => "jina_reader",
            Self::RenderedCommand => "rendered_command",
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
struct RenderedFetchConfig {
    #[serde(default)]
    command: Option<String>,
    /// How long the command may run. The `timeout_ms` of requests does not apply to it.
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct WebSearchProviderConfig {
    #[serde(default)]
    brave: ProviderConfig,
    #[serde(default)]
    tavily: ProviderConfig,
    #[serde(default)]
    exa: ProviderConfig,
    #[serde(default)]
    serper: ProviderConfig,
    #[serde(default)]
    serpapi: ProviderConfig,
    #[serde(default)]
    perplexity: ProviderConfig,
    #[serde(default)]
    gemini: ProviderConfig,
}

impl WebSearchProviderConfig {
    const fn all(&self) -> [&ProviderConfig; 7] {
        [
            &self.brave,
            &self.tavily,
            &self.exa,
            &self.serper,
            &self.serpapi,
            &self.perplexity,
            &self.gemini,
        ]
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
struct ProviderConfig {
    #[serde(default)]
    api_key: Option<SecretRef>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "backend", rename_all = "snake_case")]
enum SecretRef {
    Env { name: String },
    Sshenv,
}

impl SecretRef {
    fn resolve_legacy(&self) -> Option<String> {
        if let Self::Env { name } = self {
            return env_value(&[name.as_str()]);
        }
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CredentialSource {
    ExplicitReference,
    IntegratedAuth,
    EnvironmentFallback,
}

impl CredentialSource {
    const fn as_str(self) -> &'static str {
        match self {
            Self::ExplicitReference => "explicit_reference",
            Self::IntegratedAuth => "integrated_auth",
            Self::EnvironmentFallback => "environment_fallback",
        }
    }
}

#[derive(Clone)]
struct ProviderCredentials {
    keys: BTreeMap<String, String>,
}

impl ProviderCredentials {
    /// Read the keys configured for the plugin's providers from the host of this call.
    async fn read(context: &NativeServiceContext) -> author::Result<Self> {
        let providers = std::iter::once(EXA_PROVIDER_ID)
            .chain(WEB_API_KEY_PROVIDERS.iter().map(|(id, _, _)| *id));
        let credentials = match context
            .host
            .configured_credentials(providers.clone().map(|provider| (provider, "api_key")))
            .await
        {
            Ok(credentials) => credentials,
            Err(error @ PluginCredentialError::Unresolved { .. }) => {
                return Err(author::Error::service(
                    "credentials_unresolved",
                    error.to_string(),
                ));
            }
            // This call is given no keys. The web tools work without any.
            Err(_) => {
                return Ok(Self {
                    keys: BTreeMap::new(),
                });
            }
        };
        let keys = providers
            .filter_map(|provider| {
                credentials
                    .get(provider, "api_key")
                    .map(|value| (provider.to_owned(), value.to_owned()))
            })
            .collect();
        Ok(Self { keys })
    }

    fn key(&self, provider_id: &str) -> Option<&str> {
        self.keys.get(provider_id).map(String::as_str)
    }

    /// The Exa key and where it comes from: the configured reference, then the stored key, then
    /// the conventional environment variable.
    fn exa(&self, config: &ProviderConfig) -> Option<(String, CredentialSource)> {
        if let Some(value) = config.api_key.as_ref().and_then(SecretRef::resolve_legacy) {
            return Some((value, CredentialSource::ExplicitReference));
        }
        if let Some(value) = self.key(EXA_PROVIDER_ID) {
            // The host resolves an `sshenv` reference into the stored keys.
            let source = match config.api_key {
                Some(SecretRef::Sshenv) => CredentialSource::ExplicitReference,
                _ => CredentialSource::IntegratedAuth,
            };
            return Some((value.to_owned(), source));
        }
        env_value(&[EXA_STORAGE_KEY]).map(|value| (value, CredentialSource::EnvironmentFallback))
    }

    fn exa_key(&self, config: &ProviderConfig) -> Result<String, WebError> {
        self.exa(config)
            .map(|(value, _)| value)
            .ok_or(WebError::MissingProvider)
    }
}

#[derive(Debug, Clone, Deserialize)]
struct SearchRequest {
    query: String,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    max_results: Option<usize>,
    #[serde(default)]
    site: Option<String>,
    #[serde(default)]
    freshness: Option<String>,
    #[serde(default)]
    region: Option<String>,
    #[serde(default)]
    safe_search: Option<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    provider_options: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize)]
struct SearchResponse {
    query: String,
    provider: String,
    results: Vec<SearchResult>,
    partial: bool,
    message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SearchResult {
    title: String,
    url: String,
    snippet: String,
    published: Option<String>,
    source: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct FetchRequest {
    url: String,
    #[serde(default)]
    max_bytes: Option<usize>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    render: bool,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    provider: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct FetchResponse {
    url: String,
    final_url: String,
    status: u16,
    title: Option<String>,
    content_type: Option<String>,
    text: String,
    markdown: Option<String>,
    truncated: bool,
    rendered: bool,
    fallback_used: String,
    content_format: String,
    extraction: String,
    prompt: Option<String>,
    prompt_response: Option<String>,
    /// What the reader must know about how the page was read, such as which services got it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct WebStatusResponse {
    search: SearchStatus,
    fetch: FetchStatus,
}

#[derive(Debug, Clone, Serialize)]
struct InspectResponse {
    url: String,
    kind: String,
    recommended_tool: Option<String>,
    recommended_action: String,
    notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct SearchStatus {
    available: bool,
    provider: Option<String>,
    quality: String,
    credential_source: Option<String>,
    credential_owner: Option<String>,
    configured_providers: Vec<String>,
    recommended: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct FetchStatus {
    available: bool,
    fallbacks: Vec<String>,
    rendered_fetch: bool,
    max_bytes: usize,
}
#[derive(Debug, Clone, Deserialize)]
struct InspectRequest {
    url: String,
}

#[derive(Debug, Clone, Deserialize)]
struct BraveSearchResponse {
    #[serde(default)]
    web: Option<BraveWebResults>,
}

#[derive(Debug, Clone, Deserialize)]
struct BraveWebResults {
    #[serde(default)]
    results: Vec<BraveWebResult>,
}

#[derive(Debug, Clone, Deserialize)]
struct BraveWebResult {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    age: Option<String>,
    #[serde(default)]
    profile: Option<BraveProfile>,
}

#[derive(Debug, Clone, Deserialize)]
struct BraveProfile {
    #[serde(default)]
    name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct TavilySearchResponse {
    #[serde(default)]
    results: Vec<TavilyResult>,
}

#[derive(Debug, Clone, Deserialize)]
struct TavilyResult {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    content: String,
}

#[derive(Debug, Clone, Deserialize)]
struct SerperSearchResponse {
    #[serde(default)]
    organic: Vec<SerperResult>,
}

#[derive(Debug, Clone, Deserialize)]
struct SerperResult {
    #[serde(default)]
    title: String,
    #[serde(default)]
    link: String,
    #[serde(default)]
    snippet: String,
    #[serde(default)]
    date: Option<String>,
    #[serde(default)]
    source: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct SerpApiSearchResponse {
    #[serde(default)]
    organic_results: Vec<SerpApiResult>,
}

#[derive(Debug, Clone, Deserialize)]
struct SerpApiResult {
    #[serde(default)]
    title: String,
    #[serde(default)]
    link: String,
    #[serde(default)]
    snippet: String,
    #[serde(default)]
    date: Option<String>,
    #[serde(default)]
    source: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct PerplexitySearchResponse {
    #[serde(default)]
    choices: Vec<PerplexityChoice>,
    #[serde(default)]
    citations: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct PerplexityChoice {
    #[serde(default)]
    message: PerplexityMessage,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct PerplexityMessage {
    #[serde(default)]
    content: String,
}

#[derive(Debug, Clone, Deserialize)]
struct GeminiGenerateResponse {
    #[serde(default)]
    candidates: Vec<GeminiCandidate>,
}

#[derive(Debug, Clone, Deserialize)]
struct GeminiCandidate {
    #[serde(default)]
    content: GeminiContent,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct GeminiContent {
    #[serde(default)]
    parts: Vec<GeminiPart>,
}

#[derive(Debug, Clone, Deserialize)]
struct GeminiPart {
    #[serde(default)]
    text: String,
}

#[derive(Debug, Error)]
enum WebError {
    #[error("{0}")]
    InvalidRequest(String),
    #[error(
        "no web search provider configured; set BCODE_WEB_SEARCH_PROVIDER or a supported provider API key"
    )]
    MissingProvider,
    #[error("network request failed: {}", network_failure(.0))]
    Network(#[source] reqwest::Error),
    #[error("provider returned HTTP {status}: {body}")]
    Http { status: u16, body: String },
    #[error("response decode failed: {0}")]
    Decode(#[from] serde_json::Error),
    #[error("tool cancelled")]
    Cancelled,
    #[error(
        "rendered fetch exceeded its time limit of {0} ms (web_search.fetch.rendered.timeout_ms); the render command was stopped"
    )]
    RenderTimeout(u128),
    #[error("{error}\n{note}")]
    Noted { error: Box<Self>, note: String },
}

impl WebError {
    fn noted(self, note: String) -> Self {
        if note.is_empty() {
            return self;
        }
        Self::Noted {
            error: Box::new(self),
            note,
        }
    }
}

impl From<reqwest::Error> for WebError {
    /// Leaves out the URL, which can hold a key.
    fn from(error: reqwest::Error) -> Self {
        Self::Network(error.without_url())
    }
}

fn network_failure(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        "the request timed out".to_owned()
    } else if error.is_connect() {
        "could not connect".to_owned()
    } else {
        error.to_string()
    }
}

fn normalize_search_request(request: &mut SearchRequest) {
    for value in [
        &mut request.provider,
        &mut request.site,
        &mut request.freshness,
        &mut request.region,
        &mut request.safe_search,
    ] {
        if value.as_ref().is_some_and(|value| value.trim().is_empty()) {
            *value = None;
        }
    }
}

fn adapt_provider_options(request: &mut SearchRequest, provider: &str) -> Result<(), WebError> {
    if request.provider_options.is_none() || provider == "exa" {
        return Ok(());
    }
    if request
        .provider
        .as_deref()
        .is_some_and(|value| value != "auto")
    {
        return Err(WebError::InvalidRequest(
            "provider_options are currently supported only when provider is exa".to_string(),
        ));
    }
    request.provider_options = None;
    Ok(())
}

async fn search_async(
    mut request: SearchRequest,
    config: WebSearchConfig,
    credentials: ProviderCredentials,
    progress: Option<ProgressReporter>,
    bridge: ServiceBridge,
    invocation_id: String,
    preparation_descriptor: serde_json::Value,
) -> Result<SearchResponse, WebError> {
    validate_non_empty("query", &request.query)?;
    normalize_search_request(&mut request);
    let provider = search_provider(request.provider.as_deref(), &config, &credentials)?;
    adapt_provider_options(&mut request, &provider)?;
    if let Some(progress) = &progress {
        progress.emit(format!("search: provider selected: {provider}"));
    }
    let response = match provider.as_str() {
        "brave" => search_brave(request, &config, &credentials).await,
        "tavily" => search_tavily(request, &config, &credentials).await,
        "exa" => search_exa(request, &config, &credentials).await,
        "perplexity" | "pplx" => search_perplexity(request, &config, &credentials).await,
        "gemini" | "google_gemini" => search_gemini(request, &config, &credentials).await,
        "serper" => search_serper(request, &config, &credentials).await,
        "serpapi" | "serp_api" => search_serpapi(request, &config, &credentials).await,
        "model_native" => {
            search_model_native(&request, &bridge, &invocation_id, &preparation_descriptor)
        }
        "duckduckgo_html" | "duckduckgo" | "ddg" => search_duckduckgo_html(request, &config).await,
        _ => Err(WebError::InvalidRequest(format!(
            "unsupported web search provider: {provider}"
        ))),
    }?;
    if let Some(progress) = &progress {
        progress.emit(format!(
            "search: provider {provider} returned {} results",
            response.results.len()
        ));
    }
    Ok(response)
}

#[derive(Debug, Default, Deserialize, Serialize)]
struct WebToolPreparationDescriptor {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model_provider_route_id: Option<String>,
}

fn web_policy_operation(
    request: &bcode_tool::ToolPreparationRequest,
    definition: &ToolDefinition,
) -> Result<bcode_plugin_sdk::ToolPolicyPreparation, String> {
    let operation = match definition.name.as_str() {
        "web.fetch" => bcode_plugin_sdk::ToolPolicyOperation::Web {
            url: request
                .invocation
                .arguments
                .get("url")
                .and_then(serde_json::Value::as_str)
                .map(ToString::to_string),
        },
        "web.search" | "web.status" | "web.inspect" => {
            bcode_plugin_sdk::ToolPolicyOperation::ReadOnly
        }
        name => return Err(format!("unsupported web policy operation: {name}")),
    };
    let identity = if definition.name == "web.fetch" {
        bcode_plugin_sdk::ToolPolicyIdentity {
            aliases: vec!["web".to_string()],
            compatibility_aliases: Vec::new(),
            capabilities: Vec::new(),
            permission_category: Some("web".to_string()),
        }
    } else {
        bcode_plugin_sdk::ToolPolicyIdentity::default()
    };
    Ok(
        bcode_plugin_sdk::ToolPolicyPreparation::new(definition.name == "web.fetch", operation)
            .with_identity(identity),
    )
}

fn prepare_web_tool(
    preparation_request: &bcode_tool::ToolPreparationRequest,
    config: &bcode_plugin_sdk::PluginConfigContext,
    credentials: &ProviderCredentials,
) -> Result<bcode_tool::ToolPreparationResponse, ServiceResponse> {
    let mut response = prepare_tool(
        preparation_request,
        web_tool_definitions(config, credentials),
        web_policy_operation,
    )?;
    if preparation_request.invocation.tool_name == "web.search" {
        let route_id = preparation_request
            .host_context
            .iter()
            .filter(|entry| {
                entry.schema == bcode_tool::TOOL_INVOCATION_SERVICE_ROUTES_SCHEMA
                    && entry.schema_version == 1
            })
            .find_map(|entry| {
                serde_json::from_value::<Vec<bcode_tool::ToolInvocationServiceRoute>>(
                    entry.payload.clone(),
                )
                .ok()
            })
            .and_then(|routes| {
                routes.into_iter().find(|route| {
                    route.interface_id == bcode_model::contract::INTERFACE_ID_STR
                        && route.operations.iter().any(|operation| {
                            operation == bcode_model::contract::OP_NATIVE_WEB_SEARCH.as_str()
                        })
                })
            })
            .map(|route| route.route_id);
        response.descriptor = serde_json::to_value(WebToolPreparationDescriptor {
            model_provider_route_id: route_id,
        })
        .unwrap_or(serde_json::Value::Null);
    }
    Ok(response)
}

fn search_model_native(
    request: &SearchRequest,
    bridge: &ServiceBridge,
    invocation_id: &str,
    preparation_descriptor: &serde_json::Value,
) -> Result<SearchResponse, WebError> {
    let route_id =
        serde_json::from_value::<WebToolPreparationDescriptor>(preparation_descriptor.clone())?
            .model_provider_route_id
            .ok_or_else(|| {
                WebError::InvalidRequest(
                    "model-native search is not supported by this host".to_owned(),
                )
            })?;
    let query = request.query.clone();
    let response = bridge
        .request(&ServiceBridgeRequest::InvokeService(
            ToolInvocationServiceRequest {
                invocation_id: invocation_id.to_string(),
                request_id: format!("{invocation_id}-model-native-search"),
                route_id: Some(route_id),
                interface_id: bcode_model::contract::INTERFACE_ID_STR.to_string(),
                operation: bcode_model::contract::OP_NATIVE_WEB_SEARCH
                    .as_str()
                    .to_string(),
                payload: serde_json::to_value(NativeWebSearchRequest {
                    query: request.query.clone(),
                    max_results: request.max_results.and_then(|max| u64::try_from(max).ok()),
                    site: request.site.clone(),
                    freshness: request.freshness.clone(),
                    region: request.region.clone(),
                    safe_search: request.safe_search.clone(),
                    provider_context: bcode_model::ProviderRequestContext::default(),
                    metadata: std::collections::BTreeMap::new(),
                })?,
            },
        ))
        .map_err(|error| WebError::InvalidRequest(error.to_string()))?;
    let ServiceBridgeResponse::Service(response) = response;
    let payload = match response {
        ToolInvocationServiceResolution::Responded { payload } => payload,
        ToolInvocationServiceResolution::Cancelled => return Err(WebError::Cancelled),
        ToolInvocationServiceResolution::Unsupported => {
            return Err(WebError::InvalidRequest(
                "model-native search is not supported by this host".to_string(),
            ));
        }
        ToolInvocationServiceResolution::Failed { code, message } => {
            return Err(WebError::InvalidRequest(format!(
                "model-native search failed ({code}): {message}"
            )));
        }
    };
    let response = serde_json::from_value::<NativeWebSearchResponse>(payload)?;
    Ok(SearchResponse {
        query,
        provider: response.provider,
        results: response
            .results
            .into_iter()
            .map(|result| SearchResult {
                title: result.title,
                url: result.url,
                snippet: result.snippet,
                published: result.published,
                source: result.source,
            })
            .collect(),
        partial: response.partial,
        message: response.message,
    })
}

async fn search_brave(
    request: SearchRequest,
    config: &WebSearchConfig,
    credentials: &ProviderCredentials,
) -> Result<SearchResponse, WebError> {
    let api_key = provider_key(
        &config.providers.brave,
        "brave",
        credentials,
        &["BCODE_WEB_SEARCH_API_KEY", "BRAVE_SEARCH_API_KEY"],
    )?;
    let max_results = max_results(&request, config);
    let query = scoped_query(&request);
    let client = provider_client(request.timeout_ms, config)?;
    let mut builder = client
        .get(&config.endpoints.brave)
        .header("Accept", "application/json")
        .header("X-Subscription-Token", secret_header(&api_key)?)
        .query(&[("q", query.as_str()), ("count", &max_results.to_string())]);
    if let Some(region) = request.region.as_deref() {
        builder = builder.query(&[("country", region)]);
    }
    if let Some(freshness) = request.freshness.as_deref() {
        builder = builder.query(&[("freshness", freshness)]);
    }
    if let Some(safe_search) = request.safe_search.as_deref() {
        builder = builder.query(&[("safesearch", safe_search)]);
    }
    let body = checked_text(builder.send().await?, &api_key).await?;
    let decoded = serde_json::from_str::<BraveSearchResponse>(&body)?;
    let results = decoded
        .web
        .map_or_else(Vec::new, |web| web.results)
        .into_iter()
        .filter(|result| !result.url.is_empty())
        .take(max_results)
        .map(|result| SearchResult {
            title: html_text(&result.title),
            url: result.url,
            snippet: html_text(&result.description),
            published: result.age,
            source: result.profile.and_then(|profile| profile.name),
        })
        .collect();
    Ok(search_response(request.query, "brave", results))
}

async fn search_tavily(
    request: SearchRequest,
    config: &WebSearchConfig,
    credentials: &ProviderCredentials,
) -> Result<SearchResponse, WebError> {
    let api_key = provider_key(
        &config.providers.tavily,
        "tavily",
        credentials,
        &["TAVILY_API_KEY"],
    )?;
    let max_results = max_results(&request, config);
    let client = provider_client(request.timeout_ms, config)?;
    let body = json!({
        "query": scoped_query(&request),
        "max_results": max_results,
        "search_depth": "basic"
    });
    let text = checked_text(
        client
            .post(&config.endpoints.tavily)
            .bearer_auth(&api_key)
            .header("Accept", "application/json")
            .json(&body)
            .send()
            .await?,
        &api_key,
    )
    .await?;
    let decoded = serde_json::from_str::<TavilySearchResponse>(&text)?;
    let results = decoded
        .results
        .into_iter()
        .filter(|result| !result.url.is_empty())
        .take(max_results)
        .map(|result| SearchResult {
            title: html_text(&result.title),
            url: result.url,
            snippet: html_text(&result.content),
            published: None,
            source: Some("tavily".to_string()),
        })
        .collect();
    Ok(search_response(request.query, "tavily", results))
}
async fn search_exa(
    request: SearchRequest,
    config: &WebSearchConfig,
    credentials: &ProviderCredentials,
) -> Result<SearchResponse, WebError> {
    let api_key = credentials.exa_key(&config.providers.exa)?;
    let max_results = max_results(&request, config);
    let client = provider_client(request.timeout_ms, config)?;
    let results = exa::search_at_endpoint(
        &client,
        &api_key,
        exa::SearchInput {
            query: &request.query,
            max_results,
            site: request.site.as_deref(),
            freshness: request.freshness.as_deref(),
            region: request.region.as_deref(),
            safe_search: request.safe_search.as_deref(),
            provider_options: request.provider_options,
        },
        &config.endpoints.exa,
    )
    .await?
    .into_iter()
    .map(|result| SearchResult {
        title: result.title,
        url: result.url,
        snippet: result.snippet,
        published: result.published,
        source: Some("exa".to_string()),
    })
    .collect();
    Ok(search_response(request.query, "exa", results))
}

async fn search_perplexity(
    request: SearchRequest,
    config: &WebSearchConfig,
    credentials: &ProviderCredentials,
) -> Result<SearchResponse, WebError> {
    let api_key = provider_key(
        &config.providers.perplexity,
        "perplexity",
        credentials,
        &["PERPLEXITY_API_KEY", "PPLX_API_KEY"],
    )?;
    let max_results = max_results(&request, config);
    let client = provider_client(request.timeout_ms, config)?;
    let body = json!({
        "model": "sonar",
        "messages": [
            { "role": "system", "content": "Search the web and return concise cited results." },
            { "role": "user", "content": scoped_query(&request) }
        ],
        "return_citations": true
    });
    let text = checked_text(
        client
            .post(&config.endpoints.perplexity)
            .header("Accept", "application/json")
            .bearer_auth(&api_key)
            .json(&body)
            .send()
            .await?,
        &api_key,
    )
    .await?;
    let decoded = serde_json::from_str::<PerplexitySearchResponse>(&text)?;
    let content = decoded
        .choices
        .first()
        .map_or_else(String::new, |choice| choice.message.content.clone());
    let mut results: Vec<SearchResult> = decoded
        .citations
        .into_iter()
        .filter(|url| !url.is_empty())
        .take(max_results)
        .map(|url| SearchResult {
            title: url.clone(),
            url,
            snippet: content.clone(),
            published: None,
            source: Some("perplexity".to_string()),
        })
        .collect();
    if results.is_empty() && !content.trim().is_empty() {
        results.push(SearchResult {
            title: format!("Perplexity answer for {}", request.query),
            url: String::new(),
            snippet: content,
            published: None,
            source: Some("perplexity".to_string()),
        });
    }
    Ok(search_response(request.query, "perplexity", results))
}

async fn search_gemini(
    request: SearchRequest,
    config: &WebSearchConfig,
    credentials: &ProviderCredentials,
) -> Result<SearchResponse, WebError> {
    let api_key = provider_key(
        &config.providers.gemini,
        "gemini",
        credentials,
        &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
    )?;
    let max_results = max_results(&request, config);
    let client = provider_client(request.timeout_ms, config)?;
    let prompt = format!(
        "Search the web for this query and return up to {max_results} concise results with URLs and snippets:\n{}",
        scoped_query(&request)
    );
    let body = json!({
        "contents": [{ "parts": [{ "text": prompt }] }],
        "tools": [{ "google_search": {} }]
    });
    let text = checked_text(
        client
            .post(&config.endpoints.gemini)
            .header("x-goog-api-key", secret_header(&api_key)?)
            .header("Accept", "application/json")
            .json(&body)
            .send()
            .await?,
        &api_key,
    )
    .await?;
    let decoded = serde_json::from_str::<GeminiGenerateResponse>(&text)?;
    let content = gemini_text(&decoded);
    let results = urls_from_text(&content)
        .into_iter()
        .take(max_results)
        .map(|url| SearchResult {
            title: url.clone(),
            url,
            snippet: content.clone(),
            published: None,
            source: Some("gemini".to_string()),
        })
        .collect::<Vec<_>>();
    let results = if results.is_empty() && !content.trim().is_empty() {
        vec![SearchResult {
            title: format!("Gemini answer for {}", request.query),
            url: String::new(),
            snippet: content,
            published: None,
            source: Some("gemini".to_string()),
        }]
    } else {
        results
    };
    Ok(search_response(request.query, "gemini", results))
}

async fn search_serper(
    request: SearchRequest,
    config: &WebSearchConfig,
    credentials: &ProviderCredentials,
) -> Result<SearchResponse, WebError> {
    let api_key = provider_key(
        &config.providers.serper,
        "serper",
        credentials,
        &["SERPER_API_KEY"],
    )?;
    let max_results = max_results(&request, config);
    let client = provider_client(request.timeout_ms, config)?;
    let body = json!({ "q": scoped_query(&request), "num": max_results });
    let text = checked_text(
        client
            .post(&config.endpoints.serper)
            .header("Accept", "application/json")
            .header("X-API-KEY", secret_header(&api_key)?)
            .json(&body)
            .send()
            .await?,
        &api_key,
    )
    .await?;
    let decoded = serde_json::from_str::<SerperSearchResponse>(&text)?;
    let results = decoded
        .organic
        .into_iter()
        .filter(|result| !result.link.is_empty())
        .take(max_results)
        .map(|result| SearchResult {
            title: html_text(&result.title),
            url: result.link,
            snippet: html_text(&result.snippet),
            published: result.date,
            source: result.source,
        })
        .collect();
    Ok(search_response(request.query, "serper", results))
}

async fn search_serpapi(
    request: SearchRequest,
    config: &WebSearchConfig,
    credentials: &ProviderCredentials,
) -> Result<SearchResponse, WebError> {
    let api_key = provider_key(
        &config.providers.serpapi,
        "serpapi",
        credentials,
        &["SERPAPI_API_KEY"],
    )?;
    let max_results = max_results(&request, config);
    let client = provider_client(request.timeout_ms, config)?;
    // SerpAPI documents no header for the key, so it stays in the URL.
    let text = checked_text(
        client
            .get(&config.endpoints.serpapi)
            .query(&[
                ("engine", "google"),
                ("q", scoped_query(&request).as_str()),
                ("api_key", api_key.as_str()),
                ("num", max_results.to_string().as_str()),
            ])
            .send()
            .await?,
        &api_key,
    )
    .await?;
    let decoded = serde_json::from_str::<SerpApiSearchResponse>(&text)?;
    let results = decoded
        .organic_results
        .into_iter()
        .filter(|result| !result.link.is_empty())
        .take(max_results)
        .map(|result| SearchResult {
            title: html_text(&result.title),
            url: result.link,
            snippet: html_text(&result.snippet),
            published: result.date,
            source: result.source,
        })
        .collect();
    Ok(search_response(request.query, "serpapi", results))
}

async fn search_duckduckgo_html(
    request: SearchRequest,
    config: &WebSearchConfig,
) -> Result<SearchResponse, WebError> {
    let max_results = max_results(&request, config);
    let client = provider_client(request.timeout_ms, config)?;
    let body = checked_text(
        client
            .get(&config.endpoints.duckduckgo)
            .query(&[("q", scoped_query(&request).as_str())])
            .send()
            .await?,
        "",
    )
    .await?;
    let results = parse_duckduckgo_html_results(&body)
        .into_iter()
        .take(max_results)
        .collect();
    let mut response = search_response(request.query, "duckduckgo_html", results);
    response.message = Some(
        "No configured API search provider was found; using best-effort DuckDuckGo HTML search."
            .to_string(),
    );
    Ok(response)
}

fn parse_duckduckgo_html_results(body: &str) -> Vec<SearchResult> {
    let mut results = Vec::new();
    let mut remaining = body;
    while let Some(anchor_start) = remaining.find("result__a") {
        remaining = &remaining[anchor_start..];
        let Some(href_key) = remaining.find("href=\"") else {
            break;
        };
        let href_start = href_key + "href=\"".len();
        let Some(href_end) = remaining[href_start..].find('"') else {
            break;
        };
        let url = html_text(&remaining[href_start..href_start + href_end]);
        let Some(title_start) = remaining[href_start + href_end..].find('>') else {
            break;
        };
        let title_start = href_start + href_end + title_start + 1;
        let Some(title_end) = remaining[title_start..].find("</a>") else {
            break;
        };
        let title = html_text(&remaining[title_start..title_start + title_end]);
        let snippet = extract_duckduckgo_snippet(remaining).unwrap_or_default();
        if !url.is_empty() && !title.is_empty() {
            results.push(SearchResult {
                title,
                url: decode_duckduckgo_redirect(&url),
                snippet,
                published: None,
                source: Some("DuckDuckGo HTML".to_string()),
            });
        }
        remaining = &remaining[title_start + title_end..];
    }
    results
}

fn extract_duckduckgo_snippet(block: &str) -> Option<String> {
    let start = block.find("result__snippet")?;
    let block = &block[start..];
    let text_start = block.find('>')? + 1;
    let text_end = block[text_start..]
        .find("</a>")
        .or_else(|| block[text_start..].find("</div>"))?;
    Some(html_text(&block[text_start..text_start + text_end]))
}

fn decode_duckduckgo_redirect(url: &str) -> String {
    let Some(query_start) = url.find("uddg=") else {
        return url.to_string();
    };
    let encoded = &url[query_start + "uddg=".len()..];
    let encoded = encoded.split('&').next().unwrap_or(encoded);
    percent_decode(encoded)
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[index + 1..index + 3])
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            output.push(byte);
            index += 3;
        } else if bytes[index] == b'+' {
            output.push(b' ');
            index += 1;
        } else {
            output.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&output).to_string()
}

async fn fetch_async(
    request: FetchRequest,
    config: WebSearchConfig,
    credentials: ProviderCredentials,
    progress: Option<ProgressReporter>,
) -> Result<FetchResponse, WebError> {
    validate_url(&request.url)?;
    if request.render {
        if let Some(progress) = &progress {
            progress.emit("fetch: using rendered fetch adapter");
        }
        let mut response = fetch_rendered(&request, &config).await?;
        apply_prompt_extraction(&mut response, &request, &config, &credentials).await?;
        return Ok(response);
    }
    let hops = RedirectHops::default();
    let plain_result = fetch_plain_async(&request, &config, &hops, progress.clone()).await;
    let mut response = if should_try_jina(&fetch_fallbacks(&config), &plain_result) {
        fetch_through_reader(&request, &config, &hops, plain_result, progress.as_ref()).await?
    } else {
        plain_result?
    };
    apply_prompt_extraction(&mut response, &request, &config, &credentials).await?;
    if let Some(progress) = &progress {
        progress.emit(format!(
            "fetch: extracted {} bytes via {}",
            response.text.len(),
            response.fallback_used
        ));
    }
    Ok(response)
}

/// The addresses a page fetch was redirected to, in order. They are known even when it failed.
#[derive(Clone, Default)]
struct RedirectHops(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

impl RedirectHops {
    fn record(&self, address: &str) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(address.to_owned());
    }

    fn all(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The default redirect policy, recording each address before it is requested.
    fn policy(&self) -> reqwest::redirect::Policy {
        let hops = self.clone();
        let default = reqwest::redirect::Policy::default();
        reqwest::redirect::Policy::custom(move |attempt| {
            hops.record(attempt.url().as_str());
            default.redirect(attempt)
        })
    }
}

/// The page as a reader service reads it, or `plain_result` when the address may not go there or
/// the service fails. The result says which of these happened.
async fn fetch_through_reader(
    request: &FetchRequest,
    config: &WebSearchConfig,
    hops: &RedirectHops,
    plain_result: Result<FetchResponse, WebError>,
    progress: Option<&ProgressReporter>,
) -> Result<FetchResponse, WebError> {
    let note = if let Some(reason) = reader_refusal(request, hops, config).await {
        format!("The address was not sent to a reader service because {reason}.")
    } else {
        if let Some(progress) = progress {
            progress.emit("fetch: sending the address to the reader service r.jina.ai");
        }
        match fetch_jina_reader_async(request, config, progress).await {
            Ok(mut response) => {
                response.notes.push(
                    "The address was sent to the reader service r.jina.ai, which returned this text."
                        .to_owned(),
                );
                return Ok(response);
            }
            Err(error) => format!(
                "The address was sent to the reader service r.jina.ai, which did not return the page: {error}"
            ),
        }
    };
    match plain_result {
        Ok(mut response) => {
            response.notes.push(note);
            Ok(response)
        }
        Err(error) => Err(error.noted(note)),
    }
}

/// Why the page may not be read through a reader service. A page is private when its own address
/// or any address it redirected to is.
async fn reader_refusal(
    request: &FetchRequest,
    hops: &RedirectHops,
    config: &WebSearchConfig,
) -> Option<&'static str> {
    let mut addresses = vec![request.url.trim().to_owned()];
    addresses.extend(hops.all());
    if let Some(reason) = addresses
        .iter()
        .find_map(|address| reader_policy::refusal(address))
    {
        return Some(reason);
    }
    let limit = time_limit(request.timeout_ms, config);
    tokio::time::timeout(limit, unreachable_publicly(&addresses, config))
        .await
        .unwrap_or(Some(UNCHECKED_HOST))
}

const UNCHECKED_HOST: &str = "its host name could not be checked";

/// Why one of the hosts of `addresses` is not known to be public by the IP addresses it has.
async fn unreachable_publicly(
    addresses: &[String],
    config: &WebSearchConfig,
) -> Option<&'static str> {
    for address in addresses {
        let Some(resolved) = host_addresses(address, config).await else {
            return Some(UNCHECKED_HOST);
        };
        if !resolved.iter().all(|ip| reader_policy::is_public_ip(*ip)) {
            return Some("its host name leads to a local or private address");
        }
    }
    None
}

/// The IP addresses of the host of `address`, or `None` when it has none.
#[cfg_attr(not(test), allow(unused_variables))]
async fn host_addresses(address: &str, config: &WebSearchConfig) -> Option<Vec<std::net::IpAddr>> {
    let url = reqwest::Url::parse(address).ok()?;
    let host = url.host_str()?;
    #[cfg(test)]
    if let Some((pretended, _)) = config.endpoints.hosts.get(host) {
        return Some(vec![*pretended]);
    }
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let port = url.port_or_known_default()?;
    let addresses = tokio::net::lookup_host((host, port))
        .await
        .ok()?
        .map(|address| address.ip())
        .collect::<Vec<_>>();
    (!addresses.is_empty()).then_some(addresses)
}

async fn apply_prompt_extraction(
    response: &mut FetchResponse,
    request: &FetchRequest,
    config: &WebSearchConfig,
    credentials: &ProviderCredentials,
) -> Result<(), WebError> {
    let Some(prompt) = request
        .prompt
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok(());
    };
    let provider = fetch_extraction_provider(request, config, credentials);
    let (service, extracted) = match provider.as_str() {
        "perplexity" | "pplx" => (
            "Perplexity",
            extract_with_perplexity(prompt, response, request, config, credentials).await,
        ),
        "gemini" | "google_gemini" => (
            "Gemini",
            extract_with_gemini(prompt, response, request, config, credentials).await,
        ),
        "none" | "content" => {
            response.prompt_response = Some(
                "The prompt was not sent to a model; use the returned page text to answer it."
                    .to_owned(),
            );
            response.extraction = format!("{}+prompt_{provider}", response.extraction);
            return Ok(());
        }
        _ => {
            return Err(WebError::InvalidRequest(format!(
                "unsupported prompted fetch provider: {provider}"
            )));
        }
    };
    let note = format!("The page content and the prompt were sent to {service}.");
    match extracted {
        Ok(extracted) => {
            response.prompt_response = Some(extracted);
            response.notes.push(note);
        }
        // Without a key nothing was sent.
        Err(WebError::MissingProvider) => {
            return Err(WebError::InvalidRequest(format!(
                "no {service} API key is configured to answer the prompt"
            ))
            .noted(response.notes.join("\n")));
        }
        Err(error) => {
            response.notes.push(note);
            return Err(error.noted(response.notes.join("\n")));
        }
    }
    response.extraction = format!("{}+prompt_{provider}", response.extraction);
    Ok(())
}

fn fetch_extraction_provider(
    request: &FetchRequest,
    config: &WebSearchConfig,
    credentials: &ProviderCredentials,
) -> String {
    let provider = request
        .provider
        .clone()
        // Asking for the automatic choice leaves it to the user's setting.
        .filter(|provider| !provider.trim().eq_ignore_ascii_case("auto"))
        .or_else(|| env_value(&["BCODE_WEB_FETCH_PROVIDER"]))
        .unwrap_or_else(|| "auto".to_string())
        .trim()
        .to_ascii_lowercase();
    if provider != "auto" {
        return provider;
    }
    if provider_key(
        &config.providers.gemini,
        "gemini",
        credentials,
        &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
    )
    .is_ok()
    {
        return "gemini".to_string();
    }
    if provider_key(
        &config.providers.perplexity,
        "perplexity",
        credentials,
        &["PERPLEXITY_API_KEY", "PPLX_API_KEY"],
    )
    .is_ok()
    {
        return "perplexity".to_string();
    }
    "content".to_string()
}

async fn extract_with_perplexity(
    prompt: &str,
    response: &FetchResponse,
    request: &FetchRequest,
    config: &WebSearchConfig,
    credentials: &ProviderCredentials,
) -> Result<String, WebError> {
    let api_key = provider_key(
        &config.providers.perplexity,
        "perplexity",
        credentials,
        &["PERPLEXITY_API_KEY", "PPLX_API_KEY"],
    )?;
    let client = provider_client(request.timeout_ms, config)?;
    let content = bounded_prompt_content(&response.text);
    let body = json!({
        "model": "sonar",
        "messages": [
            { "role": "system", "content": "Answer the user's extraction prompt using only the provided fetched web content. Cite the source URL when useful." },
            { "role": "user", "content": format!("URL: {}\nTitle: {}\n\nPrompt: {}\n\nFetched content:\n{}", shared_address(response), response.title.as_deref().unwrap_or(""), prompt, content) }
        ]
    });
    let text = checked_text(
        client
            .post(&config.endpoints.perplexity)
            .header("Accept", "application/json")
            .bearer_auth(&api_key)
            .json(&body)
            .send()
            .await?,
        &api_key,
    )
    .await?;
    let decoded = serde_json::from_str::<PerplexitySearchResponse>(&text)?;
    Ok(decoded
        .choices
        .first()
        .map_or_else(String::new, |choice| choice.message.content.clone()))
}

async fn extract_with_gemini(
    prompt: &str,
    response: &FetchResponse,
    request: &FetchRequest,
    config: &WebSearchConfig,
    credentials: &ProviderCredentials,
) -> Result<String, WebError> {
    let api_key = provider_key(
        &config.providers.gemini,
        "gemini",
        credentials,
        &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
    )?;
    let client = provider_client(request.timeout_ms, config)?;
    let content = bounded_prompt_content(&response.text);
    let body = json!({
        "contents": [{
            "parts": [{
                "text": format!("Use only the fetched content below to answer the extraction prompt.\n\nURL: {}\nTitle: {}\nPrompt: {}\n\nFetched content:\n{}", shared_address(response), response.title.as_deref().unwrap_or(""), prompt, content)
            }]
        }]
    });
    let text = checked_text(
        client
            .post(&config.endpoints.gemini)
            .header("x-goog-api-key", secret_header(&api_key)?)
            .header("Accept", "application/json")
            .json(&body)
            .send()
            .await?,
        &api_key,
    )
    .await?;
    let decoded = serde_json::from_str::<GeminiGenerateResponse>(&text)?;
    Ok(gemini_text(&decoded))
}

/// The page's address for a model provider, unless it may hold a secret.
fn shared_address(response: &FetchResponse) -> &str {
    let may_be_shared = reqwest::Url::parse(&response.final_url)
        .is_ok_and(|url| !reader_policy::carries_secret(&url));
    if may_be_shared {
        &response.final_url
    } else {
        "(withheld: it may contain a password or token)"
    }
}

fn bounded_prompt_content(text: &str) -> String {
    const MAX_PROMPT_CONTENT_CHARS: usize = 40_000;
    if text.chars().count() <= MAX_PROMPT_CONTENT_CHARS {
        return text.to_string();
    }
    let mut output = truncate_chars(text, MAX_PROMPT_CONTENT_CHARS);
    output.push_str("\n\n[truncated]");
    output
}

async fn fetch_plain_async(
    request: &FetchRequest,
    config: &WebSearchConfig,
    hops: &RedirectHops,
    progress: Option<ProgressReporter>,
) -> Result<FetchResponse, WebError> {
    let max_bytes = request
        .max_bytes
        .or_else(|| config.fetch.as_ref().and_then(|fetch| fetch.max_bytes))
        .unwrap_or(DEFAULT_FETCH_MAX_BYTES)
        .clamp(1, MAX_FETCH_BYTES);
    let client = page_client(request.timeout_ms, config, hops)?;
    let response = client.get(&request.url).send().await;
    // The redirect policy is not asked about an address that the client cannot read. It then either
    // fails or returns the redirect itself.
    let unreadable_redirect = match &response {
        Ok(response) => {
            response.status().is_redirection()
                && response.headers().contains_key(reqwest::header::LOCATION)
        }
        Err(error) => error.is_builder(),
    };
    if unreadable_redirect {
        hops.record("");
    }
    let response = response?;
    let status = response.status();
    let final_url = response.url().to_string();
    if let Some(progress) = &progress {
        progress.emit(format!("fetch: response {status} from {final_url}"));
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(ToString::to_string);
    let (body, truncated) = read_body_prefix(response, max_bytes).await?;
    if let Some(progress) = &progress {
        progress.emit(format!("fetch: received {} bytes", body.len()));
    }
    let raw = String::from_utf8_lossy(&body);
    let (title, text, markdown) = if content_type
        .as_deref()
        .is_some_and(|value| value.to_ascii_lowercase().contains("html"))
    {
        html_document_text(&raw)
    } else {
        let text = raw.into_owned();
        (plain_title(&text), text, None)
    };
    Ok(FetchResponse {
        url: request.url.clone(),
        final_url,
        status: status.as_u16(),
        title,
        content_type,
        text,
        markdown,
        truncated,
        rendered: false,
        fallback_used: "plain".to_string(),
        content_format: "markdown".to_string(),
        extraction: "bcode_html".to_string(),
        prompt: request.prompt.clone(),
        prompt_response: None,
        notes: Vec::new(),
    })
}

async fn fetch_jina_reader_async(
    request: &FetchRequest,
    config: &WebSearchConfig,
    progress: Option<&ProgressReporter>,
) -> Result<FetchResponse, WebError> {
    let max_bytes = request
        .max_bytes
        .or_else(|| config.fetch.as_ref().and_then(|fetch| fetch.max_bytes))
        .unwrap_or(DEFAULT_FETCH_MAX_BYTES)
        .clamp(1, MAX_FETCH_BYTES);
    let jina_url = jina_reader_url(&config.endpoints.jina, &request.url);
    let client = provider_client(request.timeout_ms, config)?;
    let response = client.get(&jina_url).send().await?;
    let status = response.status();
    let final_url = response.url().to_string();
    if let Some(progress) = progress {
        progress.emit(format!("fetch: Jina response {status} from {final_url}"));
    }
    if !status.is_success() {
        return Err(WebError::InvalidRequest(format!(
            "it answered HTTP {status}"
        )));
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(ToString::to_string);
    let (body, truncated) = read_body_prefix(response, max_bytes).await?;
    if let Some(progress) = progress {
        progress.emit(format!("fetch: received {} bytes", body.len()));
    }
    let text = String::from_utf8_lossy(&body).to_string();
    if let Some(failure) = reader_reported_failure(&text) {
        return Err(WebError::InvalidRequest(failure));
    }
    Ok(FetchResponse {
        url: request.url.clone(),
        final_url,
        status: status.as_u16(),
        title: plain_title(&text),
        content_type,
        markdown: Some(text.clone()),
        text,
        truncated,
        rendered: false,
        fallback_used: "jina_reader".to_string(),
        content_format: "markdown".to_string(),
        extraction: "jina_reader".to_string(),
        prompt: request.prompt.clone(),
        prompt_response: None,
        notes: Vec::new(),
    })
}

/// Why the text of a successful reader response is not the page: the reader was itself refused the
/// page and says so above the content, or there is no text.
fn reader_reported_failure(text: &str) -> Option<String> {
    if text.trim().is_empty() {
        return Some("it returned no text".to_owned());
    }
    text.lines()
        .take_while(|line| !line.starts_with("Markdown Content:"))
        .take(10)
        .find_map(|line| line.strip_prefix("Warning: Target URL returned error"))
        .map(|status| format!("the page answered it with an error{status}"))
}

fn jina_reader_url(endpoint: &str, url: &str) -> String {
    format!("{endpoint}http://{}", url.trim())
}

fn should_try_jina(
    fallbacks: &[FetchFallback],
    plain_result: &Result<FetchResponse, WebError>,
) -> bool {
    if !fallbacks.contains(&FetchFallback::JinaReader) {
        return false;
    }
    plain_result.as_ref().map_or(true, |response| {
        response.status == 401
            || response.status == 403
            || response.status == 429
            || response.text.len() < 200
    })
}

fn fetch_fallbacks(config: &WebSearchConfig) -> Vec<FetchFallback> {
    let fetch = config.fetch.as_ref();
    let mut fallbacks = fetch
        .map(|fetch| fetch.fallbacks.clone())
        .filter(|fallbacks| !fallbacks.is_empty())
        .unwrap_or_else(|| vec![FetchFallback::Plain, FetchFallback::JinaReader]);
    if fetch.and_then(|fetch| fetch.reader_service) == Some(false) {
        fallbacks.retain(|fallback| *fallback != FetchFallback::JinaReader);
    }
    fallbacks
}

/// Run the configured render command. Dropping the returned future, as cancelling the tool does,
/// ends the command and its children.
async fn fetch_rendered(
    request: &FetchRequest,
    config: &WebSearchConfig,
) -> Result<FetchResponse, WebError> {
    let rendered = config
        .fetch
        .as_ref()
        .and_then(|fetch| fetch.rendered.as_ref());
    let command = rendered
        .and_then(|rendered| rendered.command.clone())
        .or_else(|| env_value(&["BCODE_WEB_RENDER_COMMAND"]))
        .ok_or_else(|| {
            WebError::InvalidRequest(
                "rendered fetch requires BCODE_WEB_RENDER_COMMAND or web_search.fetch.rendered.command"
                    .to_string(),
            )
        })?;
    let max_bytes = request
        .max_bytes
        .or_else(|| config.fetch.as_ref().and_then(|fetch| fetch.max_bytes))
        .unwrap_or(DEFAULT_FETCH_MAX_BYTES)
        .clamp(1, MAX_FETCH_BYTES);
    let runtime = ToolExecutionRuntime::new(1);
    let run = runtime.run_process(ProcessExecutionRequest {
        program: command,
        args: vec![request.url.clone()],
        cwd: None,
        // The limit below also covers output that an escaped child of the command holds open.
        timeout: None,
        max_output_bytes: max_bytes,
        inherit_environment: true,
        environment: BTreeMap::new(),
        remove_environment: Vec::new(),
    });
    let limit = Duration::from_millis(
        rendered
            .and_then(|rendered| rendered.timeout_ms)
            .unwrap_or(DEFAULT_RENDER_TIMEOUT_MS)
            .max(1),
    );
    let output = tokio::time::timeout(limit, run)
        .await
        .map_err(|_| WebError::RenderTimeout(limit.as_millis()))?
        .map_err(|error| WebError::InvalidRequest(format!("render command failed: {error}")))?;
    if output.termination != (ProcessTermination::Exited { code: 0 }) {
        return Err(WebError::InvalidRequest(format!(
            "render command failed: {}",
            String::from_utf8_lossy(&output.stderr.bytes)
        )));
    }
    let raw = String::from_utf8_lossy(&output.stdout.bytes);
    let (title, text, markdown) = html_document_text(&raw);
    Ok(FetchResponse {
        url: request.url.clone(),
        final_url: request.url.clone(),
        status: 200,
        title,
        content_type: Some("text/html; rendered=command".to_string()),
        text,
        markdown,
        truncated: output.stdout.truncated,
        rendered: true,
        fallback_used: "rendered_command".to_string(),
        content_format: "markdown".to_string(),
        extraction: "rendered_command".to_string(),
        prompt: request.prompt.clone(),
        prompt_response: None,
        notes: Vec::new(),
    })
}

fn web_tool_definitions(
    config: &bcode_plugin_sdk::PluginConfigContext,
    credentials: &ProviderCredentials,
) -> Vec<ToolDefinition> {
    let plugin_config = config
        .typed_or_default::<WebSearchConfig>()
        .unwrap_or_else(|_| WebSearchConfig::default());
    let mut tools = Vec::new();
    if search_provider(None, &plugin_config, credentials).is_ok() {
        tools.push(search_tool_definition());
    }
    tools.push(fetch_tool_definition());
    tools.push(status_tool_definition());
    tools.push(inspect_tool_definition());
    tools
}

fn list_tools(
    config: &bcode_plugin_sdk::PluginConfigContext,
    credentials: &ProviderCredentials,
) -> ToolList {
    ToolList::with_discovery(web_tool_definitions(config, credentials), |_tool| {
        bcode_tool::ToolDiscoveryPolicy::new(true)
    })
}

fn web_request_schema(operation: &str) -> Option<&'static str> {
    match operation {
        "web.search" => Some(WEB_SEARCH_REQUEST_SCHEMA),
        "web.fetch" => Some(WEB_FETCH_REQUEST_SCHEMA),
        "web.status" => Some(WEB_STATUS_REQUEST_SCHEMA),
        "web.inspect" => Some(WEB_INSPECT_REQUEST_SCHEMA),
        _ => None,
    }
}

fn web_request_visual_payload(operation: &str, arguments: &serde_json::Value) -> serde_json::Value {
    let mut payload = arguments.as_object().cloned().unwrap_or_default();
    payload.insert(
        "operation".to_owned(),
        serde_json::Value::String(operation.to_owned()),
    );
    serde_json::Value::Object(payload)
}

fn search_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: "web.search".to_string(),
        description: "Search the web through the configured search provider. Supports Brave, Tavily, Exa, Serper, SerpAPI, model-native capability detection, and best-effort DuckDuckGo HTML fallback.".to_string(),
        input_schema: json!({
            "type": "object",
            "required": ["query"],
            "properties": {
                "query": { "type": "string" },
                "provider": { "type": "string", "description": "Optional provider override. auto is a selection mode that chooses the first available configured provider: exa when its key was stored with `bcode auth login exa` or is referenced in the settings, then brave, tavily, exa, perplexity, gemini, serper, serpapi, model_native, then duckduckgo_html" },
                "max_results": { "type": "integer", "minimum": 1, "maximum": 20 },
                "site": { "type": "string", "description": "Optional domain restriction; provider adapters translate this to native filtering when supported" },
                "freshness": { "type": "string", "description": "Provider freshness filter; Exa accepts day, week, month, or year" },
                "region": { "type": "string", "description": "Provider-specific country/region code; Exa accepts a two-letter country code" },
                "safe_search": { "type": "string", "description": "Provider-specific safe-search hint. Providers without an equivalent capability ignore it" },
                "timeout_ms": { "type": "integer", "minimum": 1 },
                "provider_options": {
                    "type": "object",
                    "description": "Exa-only options, ignored when auto selects another provider and rejected with an explicit non-Exa provider: search_type, category, include_domains, exclude_domains, publication/crawl date ranges, include_text, exclude_text, content, max_characters, and max_age_hours. Unknown fields are rejected by the Exa adapter.",
                    "properties": {
                        "search_type": { "type": "string", "enum": ["auto", "fast", "instant", "deep-lite", "deep", "deep-reasoning"] },
                        "category": { "type": "string", "enum": ["company", "people", "publication", "news", "personal_site", "financial_report"] },
                        "include_domains": { "type": "array", "maxItems": 1200, "items": { "type": "string" } },
                        "exclude_domains": { "type": "array", "maxItems": 1200, "items": { "type": "string" } },
                        "start_published_date": { "type": "string" },
                        "end_published_date": { "type": "string" },
                        "start_crawl_date": { "type": "string" },
                        "end_crawl_date": { "type": "string" },
                        "include_text": { "type": "array", "maxItems": 1, "items": { "type": "string" } },
                        "exclude_text": { "type": "array", "maxItems": 1, "items": { "type": "string" } },
                        "content": { "type": "string", "enum": ["highlights", "text", "summary"] },
                        "max_characters": { "type": "integer", "minimum": 1, "maximum": 20000 },
                        "max_age_hours": { "type": "integer", "minimum": -1 }
                    },
                    "additionalProperties": false
                }
            }
        }),
    }
}

fn fetch_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: "web.fetch".to_string(),
        description: "Fetch a URL over HTTP(S) and return bounded model-visible text plus response metadata. When a public page cannot be read well, its address may be sent to the reader service r.jina.ai; this is not done for local or private hosts, or when a password or token is recognised in the address or in one it redirects to (a user part, a parameter with a telling name or a random-looking value, or a token of a well-known service). Other secrets, such as an unknown token in the path, are not recognised. `notes` in the result says when page content or an address went to another service.".to_string(),
        input_schema: json!({
            "type": "object",
            "required": ["url"],
            "properties": {
                "url": { "type": "string" },
                "max_bytes": { "type": "integer", "minimum": 1, "maximum": MAX_FETCH_BYTES },
                "timeout_ms": { "type": "integer", "minimum": 1, "description": "Time limit of each network request. Rendering has its own limit, set by web_search.fetch.rendered.timeout_ms (60 seconds by default)" },
                "render": { "type": "boolean", "description": "Use the explicit rendered-fetch command adapter configured by BCODE_WEB_RENDER_COMMAND" },
                "prompt": { "type": "string", "description": "Optional question about the page. When a Gemini or Perplexity API key is configured, this sends the page's text (up to 40,000 characters), title and address together with the prompt to that provider, which answers in prompt_response. Leave it out, or set provider to none or content, to keep the page content from being sent" },
                "provider": { "type": "string", "description": "Which provider receives the page content to answer the prompt: gemini, perplexity, none or content to send it to nobody, or auto (the default) for Gemini, then Perplexity, whichever has a key. Has no effect without a prompt" }
            }
        }),
    }
}

fn status_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: "web.status".to_string(),
        description: "Report configured and fallback web search/fetch capabilities.".to_string(),
        input_schema: json!({
            "type": "object",
            "properties": {}
        }),
    }
}

fn inspect_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: "web.inspect".to_string(),
        description: "Classify a URL and recommend the most agent-appropriate Bcode tool/action before fetching.".to_string(),
        input_schema: json!({
            "type": "object",
            "required": ["url"],
            "properties": {
                "url": { "type": "string" }
            }
        }),
    }
}

fn inspect_url(url: &str) -> Result<InspectResponse, WebError> {
    validate_url(url)?;
    let lower = url.to_ascii_lowercase();
    let (kind, recommended_tool, recommended_action, notes) = if is_git_repo_url(&lower) {
        (
            "git_repository",
            Some("git.clone".to_string()),
            "Use git.clone when available so the agent can inspect real repository files instead of rendered forge HTML.".to_string(),
            vec!["Git repository web pages are poor fetch targets for code understanding.".to_string()],
        )
    } else if std::path::Path::new(&lower)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"))
    {
        (
            "pdf",
            Some("document.extract".to_string()),
            "Use document.extract when available; web.fetch can only return raw or fallback text for PDFs.".to_string(),
            vec!["PDF extraction should preserve page text and metadata.".to_string()],
        )
    } else if is_youtube_url(&lower) {
        (
            "youtube_video",
            Some("media.transcript".to_string()),
            "Use media.transcript when available before attempting video analysis.".to_string(),
            vec![
                "Transcripts are cheaper and more agent-friendly than visual analysis.".to_string(),
            ],
        )
    } else {
        (
            "web_page",
            Some("web.fetch".to_string()),
            "Use web.fetch for a bounded Markdown-oriented page read.".to_string(),
            Vec::new(),
        )
    };
    Ok(InspectResponse {
        url: url.to_string(),
        kind: kind.to_string(),
        recommended_tool,
        recommended_action,
        notes,
    })
}

fn is_git_repo_url(lower_url: &str) -> bool {
    for host in ["github.com", "gitlab.com", "codeberg.org", "bitbucket.org"] {
        if forge_repo_url(lower_url, host) {
            return true;
        }
    }
    has_git_extension(lower_url)
}

fn has_git_extension(value: &str) -> bool {
    std::path::Path::new(value)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("git"))
}

fn forge_repo_url(lower_url: &str, host: &str) -> bool {
    let secure_prefix = format!("https://{host}/");
    let plain_prefix = format!("http://{host}/");
    if !(lower_url.starts_with(&secure_prefix) || lower_url.starts_with(&plain_prefix)) {
        return false;
    }
    let path = lower_url
        .trim_start_matches(&secure_prefix)
        .trim_start_matches(&plain_prefix);
    let mut segments = path.split('/').filter(|segment| !segment.is_empty());
    let Some(owner) = segments.next() else {
        return false;
    };
    let Some(repo) = segments.next() else {
        return false;
    };
    !matches!(owner, "features" | "topics" | "trending" | "marketplace") && !repo.is_empty()
}

fn is_youtube_url(lower_url: &str) -> bool {
    lower_url.contains("youtube.com/watch") || lower_url.contains("youtu.be/")
}

fn status_response(
    config: &WebSearchConfig,
    credentials: &ProviderCredentials,
) -> WebStatusResponse {
    let provider = search_provider(None, config, credentials).ok();
    let configured = configured_search_providers(config, credentials);
    let available = provider
        .as_deref()
        .is_some_and(|provider| search_provider_available(provider, config, credentials));
    let credential = provider.as_deref().and_then(|provider| {
        if provider == EXA_PROVIDER_ID {
            return credentials
                .exa(&config.providers.exa)
                .map(|(_, source)| source);
        }
        if !available {
            return None;
        }
        let configured = match provider {
            "brave" => &config.providers.brave,
            "tavily" => &config.providers.tavily,
            "perplexity" | "pplx" => &config.providers.perplexity,
            "gemini" | "google_gemini" => &config.providers.gemini,
            "serper" => &config.providers.serper,
            "serpapi" | "serp_api" => &config.providers.serpapi,
            _ => return None,
        };
        if configured
            .api_key
            .as_ref()
            .and_then(SecretRef::resolve_legacy)
            .is_some()
        {
            return None; // Preserve legacy status for explicit non-Exa references.
        }
        credentials
            .key(match provider {
                "pplx" => "perplexity",
                "google_gemini" => "gemini",
                "serp_api" => "serpapi",
                provider => provider,
            })
            .map(|_| CredentialSource::IntegratedAuth)
    });
    let quality = provider
        .as_deref()
        .filter(|_| available)
        .map_or("unavailable", provider_quality)
        .to_string();
    let mut recommended = Vec::new();
    if matches!(provider.as_deref(), Some(EXA_PROVIDER_ID)) && !available {
        recommended.push(
            "Run `bcode auth login exa`, configure an explicit environment reference, or set EXA_API_KEY."
                .to_owned(),
        );
    } else if let Some(provider) = provider.as_deref().filter(|_| !available) {
        recommended.push(format!(
            "The selected {provider} search provider is missing required credentials or host capability."
        ));
    } else if matches!(provider.as_deref(), Some("duckduckgo_html") | None) {
        recommended.push(
            "Configure Brave, Tavily, Exa, Perplexity, Gemini, Serper, SerpAPI, or model-native search for more stable results."
                .to_string(),
        );
    }
    let fallbacks = fetch_fallbacks(config);
    WebStatusResponse {
        search: SearchStatus {
            available,
            provider,
            quality,
            credential_source: credential.map(|source| source.as_str().to_owned()),
            credential_owner: credential.map(|_| WEB_SEARCH_PLUGIN_ID.to_owned()),
            configured_providers: configured,
            recommended,
        },
        fetch: FetchStatus {
            available: true,
            rendered_fetch: rendered_fetch_available(config),
            max_bytes: config
                .fetch
                .as_ref()
                .and_then(|fetch| fetch.max_bytes)
                .unwrap_or(DEFAULT_FETCH_MAX_BYTES),
            fallbacks: fallbacks
                .into_iter()
                .map(FetchFallback::as_str)
                .map(ToString::to_string)
                .collect(),
        },
    }
}

fn search_provider_available(
    provider: &str,
    config: &WebSearchConfig,
    credentials: &ProviderCredentials,
) -> bool {
    match provider {
        "brave" => provider_key(
            &config.providers.brave,
            "brave",
            credentials,
            &["BCODE_WEB_SEARCH_API_KEY", "BRAVE_SEARCH_API_KEY"],
        )
        .is_ok(),
        "tavily" => provider_key(
            &config.providers.tavily,
            "tavily",
            credentials,
            &["TAVILY_API_KEY"],
        )
        .is_ok(),
        "exa" => credentials.exa(&config.providers.exa).is_some(),
        "perplexity" | "pplx" => provider_key(
            &config.providers.perplexity,
            "perplexity",
            credentials,
            &["PERPLEXITY_API_KEY", "PPLX_API_KEY"],
        )
        .is_ok(),
        "gemini" | "google_gemini" => provider_key(
            &config.providers.gemini,
            "gemini",
            credentials,
            &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
        )
        .is_ok(),
        "serper" => provider_key(
            &config.providers.serper,
            "serper",
            credentials,
            &["SERPER_API_KEY"],
        )
        .is_ok(),
        "serpapi" | "serp_api" => provider_key(
            &config.providers.serpapi,
            "serpapi",
            credentials,
            &["SERPAPI_API_KEY"],
        )
        .is_ok(),
        "model_native" => config.model_native_available,
        "duckduckgo_html" => config.allow_best_effort_no_key,
        _ => false,
    }
}

fn provider_quality(provider: &str) -> &'static str {
    match provider {
        "duckduckgo_html" => "best_effort",
        "model_native" => "model_provider_native",
        _ => "configured_api",
    }
}

/// The usable providers in the order in which `auto` prefers them.
fn configured_search_providers(
    config: &WebSearchConfig,
    credentials: &ProviderCredentials,
) -> Vec<String> {
    const ORDER: &[&str] = &[
        "brave",
        "tavily",
        "exa",
        "perplexity",
        "gemini",
        "serper",
        "serpapi",
        "model_native",
        "duckduckgo_html",
    ];
    // Someone who logged in to Exa or configured its key chose it. A key that merely is in the
    // environment did not.
    let exa_first = credentials
        .exa(&config.providers.exa)
        .is_some_and(|(_, source)| source != CredentialSource::EnvironmentFallback);
    let first = exa_first.then_some(EXA_PROVIDER_ID);
    first
        .into_iter()
        .chain(
            ORDER
                .iter()
                .copied()
                .filter(|provider| Some(*provider) != first),
        )
        .filter(|provider| search_provider_available(provider, config, credentials))
        .map(str::to_owned)
        .collect()
}

fn rendered_fetch_available(config: &WebSearchConfig) -> bool {
    config
        .fetch
        .as_ref()
        .and_then(|fetch| fetch.rendered.as_ref())
        .and_then(|rendered| rendered.command.as_ref())
        .is_some()
        || env_value(&["BCODE_WEB_RENDER_COMMAND"]).is_some()
}

fn search_response(query: String, provider: &str, results: Vec<SearchResult>) -> SearchResponse {
    SearchResponse {
        query,
        provider: provider.to_string(),
        results,
        partial: false,
        message: None,
    }
}

fn max_results(request: &SearchRequest, config: &WebSearchConfig) -> usize {
    request
        .max_results
        .or(config.max_results)
        .unwrap_or(DEFAULT_MAX_RESULTS)
        .clamp(1, 20)
}

fn scoped_query(request: &SearchRequest) -> String {
    let mut query = request.query.trim().to_string();
    if let Some(site) = request
        .site
        .as_deref()
        .map(str::trim)
        .filter(|site| !site.is_empty())
    {
        query = format!("site:{site} {query}");
    }
    query
}

fn explicit_search_provider(provider: &str) -> Result<String, WebError> {
    const SUPPORTED: &[&str] = &[
        "brave",
        "tavily",
        "exa",
        "perplexity",
        "pplx",
        "gemini",
        "google_gemini",
        "serper",
        "serpapi",
        "serp_api",
        "model_native",
        "duckduckgo_html",
    ];
    if SUPPORTED.contains(&provider) {
        Ok(provider.to_string())
    } else {
        Err(WebError::InvalidRequest(format!(
            "unsupported web search provider: {provider}"
        )))
    }
}

fn search_provider(
    explicit: Option<&str>,
    config: &WebSearchConfig,
    credentials: &ProviderCredentials,
) -> Result<String, WebError> {
    let provider = explicit
        .map(str::to_string)
        .or_else(|| config.provider.clone())
        .or_else(|| env_value(&["BCODE_WEB_SEARCH_PROVIDER"]))
        .unwrap_or_else(|| "auto".to_string())
        .trim()
        .to_ascii_lowercase();
    if provider != "auto" {
        return explicit_search_provider(&provider);
    }
    configured_search_providers(config, credentials)
        .into_iter()
        .next()
        .ok_or(WebError::MissingProvider)
}

fn gemini_text(response: &GeminiGenerateResponse) -> String {
    response
        .candidates
        .iter()
        .flat_map(|candidate| candidate.content.parts.iter())
        .map(|part| part.text.trim())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn urls_from_text(text: &str) -> Vec<String> {
    text.split_whitespace()
        .filter_map(|token| {
            let token = token.trim_matches(|character: char| {
                matches!(
                    character,
                    '(' | ')' | '[' | ']' | ',' | '.' | ';' | '"' | '\''
                )
            });
            (token.starts_with("http://") || token.starts_with("https://"))
                .then(|| token.to_string())
        })
        .collect()
}

fn provider_key(
    config: &ProviderConfig,
    provider_id: &str,
    credentials: &ProviderCredentials,
    names: &[&str],
) -> Result<String, WebError> {
    // Material is resolved only for the invoking plugin and requested provider.
    // Never attempt a different provider's key after the caller has selected a provider.
    config
        .api_key
        .as_ref()
        .and_then(SecretRef::resolve_legacy)
        .or_else(|| credentials.key(provider_id).map(str::to_owned))
        .or_else(|| env_value(names))
        .ok_or(WebError::MissingProvider)
}

fn time_limit(timeout_ms: Option<u64>, config: &WebSearchConfig) -> Duration {
    Duration::from_millis(
        timeout_ms
            .or(config.timeout_ms)
            .unwrap_or(DEFAULT_TIMEOUT_MS)
            .max(1),
    )
}

/// A client for pages. The addresses it is redirected to are recorded in `hops`.
fn page_client(
    timeout_ms: Option<u64>,
    config: &WebSearchConfig,
    hops: &RedirectHops,
) -> Result<Client, WebError> {
    build_client(timeout_ms, config, hops.policy())
}

/// A client for services that are given a key or an address. It follows no redirect, which would
/// take them to another host.
fn provider_client(timeout_ms: Option<u64>, config: &WebSearchConfig) -> Result<Client, WebError> {
    build_client(timeout_ms, config, reqwest::redirect::Policy::none())
}

fn build_client(
    timeout_ms: Option<u64>,
    config: &WebSearchConfig,
    redirect: reqwest::redirect::Policy,
) -> Result<Client, WebError> {
    let builder = Client::builder()
        .timeout(time_limit(timeout_ms, config))
        .redirect(redirect)
        // The page a redirect leads to is not told the address, which can hold a token.
        .referer(false)
        .user_agent(USER_AGENT);
    #[cfg(test)]
    let builder = config
        .endpoints
        .hosts
        .iter()
        .fold(builder.no_proxy(), |builder, (host, (_, server))| {
            builder.resolve(host, *server)
        });
    Ok(builder.build()?)
}

/// A header value that is not shown in debug output.
fn secret_header(value: &str) -> Result<HeaderValue, WebError> {
    let mut header = HeaderValue::from_str(value).map_err(|_| {
        WebError::InvalidRequest("the API key holds characters a header cannot carry".to_owned())
    })?;
    header.set_sensitive(true);
    Ok(header)
}

/// Read at most `max_bytes` of a body, and whether there was more. The rest is never received,
/// so the server does not decide how much memory a fetch takes.
async fn read_body_prefix(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<(Vec<u8>, bool), WebError> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        let remaining = max_bytes - body.len();
        if chunk.len() > remaining {
            body.extend_from_slice(&chunk[..remaining]);
            return Ok((body, true));
        }
        body.extend_from_slice(&chunk);
    }
    Ok((body, false))
}

/// The body of a successful response to a request made with `api_key`.
async fn checked_text(response: reqwest::Response, api_key: &str) -> Result<String, WebError> {
    let status = response.status();
    let body = response.text().await?;
    if status.is_success() {
        Ok(body)
    } else {
        // Redacted before it is cut, which could leave a part of the key.
        let body = Redactor::new([api_key.to_owned()]).text(&body);
        Err(WebError::Http {
            status: status.as_u16(),
            body: truncate_chars(&body, 1_000),
        })
    }
}

fn env_value(names: &[&str]) -> Option<String> {
    // Use the provider-owned declarations for conventional keys. Explicitly configured
    // arbitrary environment references retain their original first-nonblank behavior.
    static DECLARED: std::sync::OnceLock<Vec<AuthProviderContribution>> =
        std::sync::OnceLock::new();
    for provider in DECLARED.get_or_init(web_auth_provider_contributions) {
        let AuthMethodContribution::SecretFields { fields, .. } = &provider.methods[0] else {
            continue;
        };
        let field = &fields[0];
        if field
            .invocation_env
            .iter()
            .map(String::as_str)
            .eq(names.iter().copied())
        {
            return field
                .first_invocation_env_value(|name| env::var(name).ok())
                .map(|(_, value)| value);
        }
    }
    names.iter().find_map(|name| match env::var(name) {
        Ok(value) if !value.trim().is_empty() => Some(value),
        _ => None,
    })
}

fn validate_non_empty(field: &str, value: &str) -> Result<(), WebError> {
    if value.trim().is_empty() {
        Err(WebError::InvalidRequest(format!(
            "{field} must not be empty"
        )))
    } else {
        Ok(())
    }
}

fn validate_url(url: &str) -> Result<(), WebError> {
    validate_non_empty("url", url)?;
    let lower = url.trim().to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        Ok(())
    } else {
        Err(WebError::InvalidRequest(
            "url must start with http:// or https://".to_string(),
        ))
    }
}
fn html_document_text(input: &str) -> (Option<String>, String, Option<String>) {
    let title = extract_between_case_insensitive(input, "<title", "</title>")
        .and_then(|raw| raw.split_once('>').map(|(_, text)| html_text(text)))
        .filter(|text| !text.is_empty());
    let body = extract_preferred_body(input).unwrap_or(input);
    let markdown = html_to_markdown(body);
    let text = collapse_blank_lines(&markdown);
    (title.or_else(|| plain_title(&text)), text, Some(markdown))
}

fn extract_preferred_body(input: &str) -> Option<&str> {
    select_longest_element(input, &["main", "article"])
        .or_else(|| select_longest_element(input, &["body"]))
}

fn select_longest_element<'a>(input: &'a str, tags: &[&str]) -> Option<&'a str> {
    tags.iter()
        .flat_map(|tag| extract_elements(input, tag))
        .max_by_key(|candidate| readable_score(candidate))
}

fn extract_elements<'a>(input: &'a str, tag: &str) -> Vec<&'a str> {
    let mut elements = Vec::new();
    let lower = input.to_ascii_lowercase();
    let start_token = format!("<{tag}");
    let end_token = format!("</{tag}>");
    let mut search_from = 0;
    while let Some(relative_start) = lower[search_from..].find(&start_token) {
        let start = search_from + relative_start;
        let Some(relative_content_start) = input[start..].find('>') else {
            break;
        };
        let content_start = start + relative_content_start + 1;
        let Some(relative_end) = lower[content_start..].find(&end_token) else {
            break;
        };
        let end = content_start + relative_end;
        elements.push(&input[content_start..end]);
        search_from = end + end_token.len();
    }
    elements
}

fn readable_score(input: &str) -> usize {
    let text = html_text(input);
    text.chars()
        .filter(|character| !character.is_whitespace())
        .count()
}

fn extract_between_case_insensitive<'a>(input: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let lower = input.to_ascii_lowercase();
    let range_start = lower.find(&start.to_ascii_lowercase())?;
    let range_end = lower[range_start..].find(&end.to_ascii_lowercase())? + range_start + end.len();
    Some(&input[range_start..range_end])
}

fn html_to_markdown(input: &str) -> String {
    let without_noise = remove_noise_elements(input);
    let mut output = String::with_capacity(without_noise.len());
    let mut tag = String::new();
    let mut in_tag = false;
    let mut in_entity = false;
    let mut entity = String::new();
    for character in without_noise.chars() {
        if in_tag {
            if character == '>' {
                push_tag_marker(&mut output, &tag);
                tag.clear();
                in_tag = false;
            } else {
                tag.push(character);
            }
            continue;
        }
        if in_entity {
            if character == ';' {
                output.push_str(decode_entity(&entity));
                entity.clear();
                in_entity = false;
            } else if entity.len() < 16 {
                entity.push(character);
            } else {
                output.push('&');
                output.push_str(&entity);
                entity.clear();
                in_entity = false;
            }
            continue;
        }
        match character {
            '<' => in_tag = true,
            '&' => in_entity = true,
            _ => output.push(character),
        }
    }
    collapse_blank_lines(&output)
}

fn remove_noise_elements(input: &str) -> String {
    let mut output = input.to_string();
    for tag in ["script", "style", "nav", "footer", "aside", "svg"] {
        output = remove_element_case_insensitive(&output, tag);
    }
    output
}

fn remove_element_case_insensitive(input: &str, tag: &str) -> String {
    let mut output = String::new();
    let mut remaining = input;
    let start_token = format!("<{tag}");
    let end_token = format!("</{tag}>");
    loop {
        let lower = remaining.to_ascii_lowercase();
        let Some(start) = lower.find(&start_token) else {
            output.push_str(remaining);
            break;
        };
        output.push_str(&remaining[..start]);
        let Some(relative_end) = lower[start..].find(&end_token) else {
            break;
        };
        let end = start + relative_end + end_token.len();
        remaining = &remaining[end..];
    }
    output
}

fn push_tag_marker(output: &mut String, tag: &str) {
    let normalized = tag
        .trim_start_matches('/')
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    match normalized.as_str() {
        "h1" => output.push_str("\n\n# "),
        "h2" => output.push_str("\n\n## "),
        "h3" => output.push_str("\n\n### "),
        "h4" | "h5" | "h6" => output.push_str("\n\n#### "),
        "p" | "div" | "section" | "article" | "main" | "br" | "tr" => output.push_str("\n\n"),
        "li" => output.push_str("\n* "),
        "td" | "th" => output.push_str(" | "),
        "pre" => output.push_str("\n\n```\n"),
        "code" => output.push('`'),
        _ if normalized == "a" => {
            if let Some(href) = tag_attribute(tag, "href") {
                output.push_str(" [");
                output.push_str(&href);
                output.push_str("] ");
            } else {
                output.push(' ');
            }
        }
        _ => output.push(' '),
    }
}

fn tag_attribute(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let key = format!("{name}=");
    let start = lower.find(&key)? + key.len();
    let quote = tag[start..].chars().next()?;
    if quote == '"' || quote == '\'' {
        let value_start = start + quote.len_utf8();
        let end = tag[value_start..].find(quote)? + value_start;
        Some(html_text(&tag[value_start..end]))
    } else {
        let end = tag[start..]
            .find(char::is_whitespace)
            .map_or(tag.len(), |end| start + end);
        Some(html_text(&tag[start..end]))
    }
}

fn html_text(input: &str) -> String {
    collapse_whitespace(&html_to_markdown(input))
}

fn decode_entity(entity: &str) -> &str {
    match entity {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" | "#39" => "'",
        _ => " ",
    }
}

fn collapse_whitespace(input: &str) -> String {
    let mut output = String::new();
    let mut last_was_space = false;
    for character in input.chars() {
        if character.is_whitespace() {
            if !last_was_space {
                output.push(' ');
                last_was_space = true;
            }
        } else {
            output.push(character);
            last_was_space = false;
        }
    }
    output.trim().to_string()
}

fn collapse_blank_lines(input: &str) -> String {
    let mut output = String::new();
    let mut blank_lines = 0_u8;
    for line in input.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if blank_lines < 2 && !output.is_empty() {
            output.push_str("\n\n");
            blank_lines += 1;
        }
        output.push_str(line);
    }
    output.trim().to_string()
}

fn plain_title(text: &str) -> Option<String> {
    text.lines()
        .next()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| truncate_chars(line, 120))
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    input.chars().take(max_chars).collect()
}

fn search_tool_response(value: &SearchResponse, tool_call_id: &str) -> ToolInvocationResponse {
    match serde_json::to_string_pretty(value).and_then(|output| {
        let payload = serde_json::to_value(value)?;
        Ok((output, payload))
    }) {
        Ok((output, payload)) => ToolInvocationResponse {
            output,
            is_error: false,
            content: Vec::new(),
            full_output: None,
            result: Some(web_artifact_result(
                tool_call_id,
                "search",
                WEB_SEARCH_RESULTS_SCHEMA,
                "Search results",
                payload,
            )),
        },
        Err(error) => tool_error(error.to_string()),
    }
}

fn json_tool_response_with_artifact<T: Serialize>(
    value: &T,
    tool_call_id: &str,
    artifact_suffix: &str,
    schema: &str,
    title: &str,
) -> ToolInvocationResponse {
    match serde_json::to_string_pretty(value).and_then(|output| {
        let payload = serde_json::to_value(value)?;
        Ok((output, payload))
    }) {
        Ok((output, payload)) => ToolInvocationResponse {
            output,
            is_error: false,
            content: Vec::new(),
            full_output: None,
            result: Some(web_artifact_result(
                tool_call_id,
                artifact_suffix,
                schema,
                title,
                payload,
            )),
        },
        Err(error) => tool_error(error.to_string()),
    }
}

fn web_artifact_result(
    tool_call_id: &str,
    artifact_suffix: &str,
    schema: &str,
    title: &str,
    payload: serde_json::Value,
) -> ToolInvocationResult {
    ToolInvocationResult::Artifact {
        artifact: ToolArtifact {
            artifact_id: format!("{tool_call_id}-web-{artifact_suffix}"),
            producer_plugin_id: WEB_SEARCH_PLUGIN_ID.to_string(),
            schema: schema.to_string(),
            schema_version: 1,
            tool_call_id: Some(tool_call_id.to_string()),
            title: Some(title.to_string()),
            metadata: payload,
            refs: Vec::new(),
        },
    }
}

const fn tool_error(output: String) -> ToolInvocationResponse {
    ToolInvocationResponse {
        output,
        is_error: true,
        content: Vec::new(),
        full_output: None,
        result: None,
    }
}

/// Builds the TUI registry that renders the web tools' request and result cards, under the
/// visual adapter IDs declared in the plugin manifest.
#[cfg(feature = "frontend")]
#[must_use]
pub fn web_search_tui_registry() -> bcode_plugin_sdk::tui::PluginTuiRegistry {
    let mut registry = bcode_plugin_sdk::tui::PluginTuiRegistry::default();
    registry.register_visual_adapter(
        [
            "web-search-request-card",
            "web-fetch-request-card",
            "web-status-request-card",
            "web-inspect-request-card",
            "web-search-results-card",
            "web-fetch-result-card",
            "web-status-card",
            "web-inspect-result-card",
        ],
        Box::new(web_search_tui::WebSearchTuiVisualAdapter),
    );
    registry
}

fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    let registrations = bcode_plugin_sdk::definition::ProductRegistrations::default();
    #[cfg(feature = "frontend")]
    let registrations = registrations.with_frontend(web_search_tui_registry);
    registrations
}

bcode_plugin_sdk::declared_plugin!(
    WebSearchPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [(
        bcode_tool::contract::SERVICE_DESCRIPTOR,
        bcode_tool::bpdl::SERVICE_PACKAGES
    )],
    frontend = product_registrations(),
);
#[cfg(test)]
mod privacy_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_plugin_sdk::definition::invocation_services::{
        ConfiguredCredentials, ConfiguredName, HostAnswer,
    };

    #[test]
    fn shared_definition_tracks_frontend_capability_without_packaging_feature() {
        use bcode_plugin_sdk::definition::ComponentRole;
        let definition = plugin_definition();
        assert!(definition.metadata.roles.contains(&ComponentRole::Backend));
        assert_eq!(
            definition.metadata.roles.contains(&ComponentRole::Frontend),
            cfg!(feature = "frontend")
        );
        let registrations = product_registrations();
        assert_eq!(registrations.frontend.is_some(), cfg!(feature = "frontend"));
    }

    #[test]
    fn registered_web_provider_keys_preserve_conventional_order() {
        for (provider, expected) in [
            (
                "brave",
                &["BCODE_WEB_SEARCH_API_KEY", "BRAVE_SEARCH_API_KEY"][..],
            ),
            ("tavily", &["TAVILY_API_KEY"][..]),
            ("exa", &["EXA_API_KEY"][..]),
            ("perplexity", &["PERPLEXITY_API_KEY", "PPLX_API_KEY"][..]),
            ("gemini", &["GEMINI_API_KEY", "GOOGLE_API_KEY"][..]),
            ("serper", &["SERPER_API_KEY"][..]),
            ("serpapi", &["SERPAPI_API_KEY"][..]),
        ] {
            let contribution = web_auth_provider_contributions()
                .into_iter()
                .find(|entry| entry.provider_id == provider)
                .expect("provider registered");
            contribution.validate().expect("valid provider");
            let AuthMethodContribution::SecretFields { fields, .. } = &contribution.methods[0]
            else {
                panic!("API-key provider");
            };
            assert_eq!(
                fields[0]
                    .invocation_env
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                expected
            );
        }
    }

    #[test]
    fn exa_auth_registration_declares_conventional_environment_source() {
        let contribution = exa_auth_provider_contribution();
        contribution.validate().unwrap();
        let AuthMethodContribution::SecretFields { fields, .. } = &contribution.methods[0] else {
            panic!("Exa requires an API key");
        };
        assert_eq!(fields[0].invocation_env, ["EXA_API_KEY"]);
    }

    #[test]
    fn deactivation_releases_runtime_work() {
        let plugin = WebSearchPlugin::default();
        let task = plugin
            .runtime
            .get()
            .expect("runtime")
            .spawn(std::future::pending::<()>());
        let host = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("host runtime");
        host.block_on(plugin.runtime.release(Duration::from_secs(5)))
            .expect("shutdown");
        assert!(task.is_finished());
        assert!(plugin.runtime.get().unwrap().block_on(async {}).is_err());
        host.block_on(plugin.runtime.release(Duration::from_secs(5)))
            .expect("idempotent shutdown");
    }
    use std::sync::Mutex;

    static EXA_ENV: Mutex<()> = Mutex::new(());

    struct ExaEnvGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        previous: Option<std::ffi::OsString>,
    }

    impl ExaEnvGuard {
        fn set(value: Option<&str>) -> Self {
            let lock = EXA_ENV.lock().expect("Exa environment lock");
            let previous = std::env::var_os(EXA_STORAGE_KEY);
            unsafe {
                if let Some(value) = value {
                    std::env::set_var(EXA_STORAGE_KEY, value);
                } else {
                    std::env::remove_var(EXA_STORAGE_KEY);
                }
            }
            Self {
                _lock: lock,
                previous,
            }
        }
    }

    impl Drop for ExaEnvGuard {
        fn drop(&mut self) {
            unsafe {
                if let Some(previous) = &self.previous {
                    std::env::set_var(EXA_STORAGE_KEY, previous);
                } else {
                    std::env::remove_var(EXA_STORAGE_KEY);
                }
            }
        }
    }

    /// A host whose configuration holds these keys, by provider.
    #[derive(Clone, Default)]
    struct ConfiguredKeys(BTreeMap<String, String>);

    impl bcode_plugin_sdk::InvocationHost for ConfiguredKeys {
        fn configured_credentials(
            &self,
            names: Vec<ConfiguredName>,
        ) -> HostAnswer<Result<ConfiguredCredentials, PluginCredentialError>> {
            let mut found = ConfiguredCredentials::default();
            for name in names {
                assert_eq!(name.credential_id, "api_key");
                if let Some(value) = self.0.get(&name.provider_id) {
                    found.insert(name, value.clone()).expect("test key");
                }
            }
            Box::pin(std::future::ready(Ok(found)))
        }
    }

    fn provider_credentials(keys: &ConfiguredKeys) -> ProviderCredentials {
        let context = NativeServiceContext {
            plugin_id: WEB_SEARCH_PLUGIN_ID.to_owned(),
            request: ServiceRequest {
                interface_id: bcode_tool::contract::INTERFACE_ID_STR.to_owned(),
                operation: bcode_tool::contract::OP_INVOKE_TOOL.as_str().to_owned(),
                payload: Vec::new(),
            },
            config: bcode_plugin_sdk::PluginConfigContext::default(),
            events: ServiceEventEmitter::default(),
            cancellation: bcode_plugin_sdk::ServiceCancellation::default(),
            bridge: ServiceBridge::default(),
            host: bcode_plugin_sdk::InvocationHostPort::serving(
                std::sync::Arc::new(keys.clone()),
                bcode_plugin_sdk::ServiceCancellation::default(),
            ),
            transient_progress_limits: bcode_plugin_sdk::TransientProgressLimits::default(),
        };
        futures::executor::block_on(ProviderCredentials::read(&context)).expect("credentials")
    }

    fn configured_exa(secret: Option<&str>) -> ConfiguredKeys {
        ConfiguredKeys(
            secret
                .map(|secret| (EXA_PROVIDER_ID.to_owned(), secret.to_owned()))
                .into_iter()
                .collect(),
        )
    }

    #[test]
    fn plugin_contributes_its_auth_providers_at_activation() {
        use activation::point::Behavior as _;
        let contributions = futures::executor::block_on(
            WebSearchPlugin::default().contributions(&Call::detached()),
        )
        .expect("contributions");
        assert_eq!(
            contributions.auth_providers.len(),
            web_auth_provider_contributions().len()
        );
        for (value, expected) in contributions
            .auth_providers
            .into_iter()
            .zip(web_auth_provider_contributions())
        {
            let contribution: AuthProviderContribution =
                serde_json::from_value(value).expect("contribution decodes");
            assert_eq!(contribution, expected);
            contribution
                .validate()
                .expect("contributed provider is valid");
        }
    }

    #[test]
    fn auth_contribution_declares_exa_api_key_contract() {
        let contribution = exa_auth_provider_contribution();
        contribution.validate().expect("valid Exa contribution");
        assert_eq!(contribution.provider_id, EXA_PROVIDER_ID);
        assert_eq!(contribution.methods.len(), 1);
        let AuthMethodContribution::SecretFields {
            method_id,
            fields,
            supports_verification,
            supports_revocation,
            ..
        } = &contribution.methods[0]
        else {
            panic!("Exa must use generic secret-field enrollment");
        };
        assert_eq!(method_id, "api_key");
        assert!(!supports_verification);
        assert!(!supports_revocation);
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].credential_id, EXA_CREDENTIAL_ID);
        assert_eq!(fields[0].storage_key, EXA_STORAGE_KEY);
    }

    #[test]
    fn web_key_source_precedence_keeps_explicit_reference_above_stored_key() {
        let _env = ExaEnvGuard::set(None);
        let name = "BCODE_TEST_WEB_EXPLICIT_REFERENCE";
        let previous = std::env::var_os(name);
        unsafe { std::env::set_var(name, "explicit-value") };
        let config = ProviderConfig {
            api_key: Some(SecretRef::Env { name: name.into() }),
        };
        let mut keys = ConfiguredKeys::default();
        keys.0.insert("tavily".into(), "stored-value".into());
        let credentials = provider_credentials(&keys);
        assert_eq!(
            provider_key(&config, "tavily", &credentials, &["BCODE_UNUSED_KEY"]).unwrap(),
            "explicit-value"
        );
        match previous {
            Some(value) => unsafe { std::env::set_var(name, value) },
            None => unsafe { std::env::remove_var(name) },
        }
    }

    #[test]
    fn every_registered_web_provider_consumes_only_its_owned_key() {
        for &(provider, _, names) in WEB_API_KEY_PROVIDERS {
            let mut keys = ConfiguredKeys::default();
            keys.0
                .insert(provider.to_owned(), format!("stored-{provider}"));
            let credentials = provider_credentials(&keys);
            let config = WebSearchConfig::default();
            assert_eq!(
                provider_key(&ProviderConfig::default(), provider, &credentials, names).unwrap(),
                format!("stored-{provider}")
            );
            assert!(search_provider_available(provider, &config, &credentials));
            assert!(
                configured_search_providers(&config, &credentials).contains(&provider.to_owned())
            );
            let other = WEB_API_KEY_PROVIDERS
                .iter()
                .map(|(id, _, _)| *id)
                .find(|id| *id != provider)
                .unwrap();
            assert!(credentials.key(other).is_none());
        }
    }

    #[test]
    fn saved_non_exa_provider_key_is_used_for_selection_search_and_fetch_without_env() {
        let mut keys = ConfiguredKeys::default();
        keys.0.insert("gemini".into(), "integrated-gemini".into());
        let credentials = provider_credentials(&keys);
        let config = WebSearchConfig::default();
        assert_eq!(
            search_provider(None, &config, &credentials).unwrap(),
            "gemini"
        );
        assert_eq!(
            fetch_extraction_provider(
                &FetchRequest {
                    url: "https://example.com".into(),
                    max_bytes: None,
                    timeout_ms: None,
                    render: false,
                    prompt: None,
                    provider: None,
                },
                &config,
                &credentials
            ),
            "gemini"
        );
        assert_eq!(
            provider_key(
                &config.providers.gemini,
                "gemini",
                &credentials,
                &["BCODE_UNUSED_KEY"]
            )
            .unwrap(),
            "integrated-gemini"
        );
        let status = status_response(&config, &credentials);
        assert_eq!(
            status.search.credential_source.as_deref(),
            Some("integrated_auth")
        );
        assert_eq!(
            status.search.credential_owner.as_deref(),
            Some(WEB_SEARCH_PLUGIN_ID)
        );
        assert!(
            !serde_json::to_string(&status)
                .unwrap()
                .contains("integrated-gemini")
        );
        let other = provider_credentials(&ConfiguredKeys::default());
        assert!(
            provider_key(
                &config.providers.gemini,
                "gemini",
                &other,
                &["BCODE_UNUSED_KEY"]
            )
            .is_err()
        );
        assert!(
            provider_key(
                &config.providers.brave,
                "brave",
                &credentials,
                &["BCODE_UNUSED_KEY"]
            )
            .is_err()
        );
    }

    #[test]
    fn integrated_exa_credential_has_canonical_owner_and_redacted_status() {
        let config = WebSearchConfig {
            provider: Some(EXA_PROVIDER_ID.to_owned()),
            ..WebSearchConfig::default()
        };
        let keys = configured_exa(Some("integrated-test-secret"));
        let credentials = provider_credentials(&keys);
        assert_eq!(
            credentials.exa_key(&config.providers.exa).expect("Exa key"),
            "integrated-test-secret"
        );
        let status = status_response(&config, &credentials);
        assert!(status.search.available);
        assert_eq!(
            status.search.credential_source.as_deref(),
            Some("integrated_auth")
        );
        assert_eq!(
            status.search.credential_owner.as_deref(),
            Some(WEB_SEARCH_PLUGIN_ID)
        );
        let encoded = serde_json::to_string(&status).expect("status encodes");
        assert!(!encoded.contains("integrated-test-secret"));
    }

    #[test]
    fn explicit_reference_is_reported_without_exposing_value() {
        let _env = ExaEnvGuard::set(None);
        unsafe {
            std::env::set_var(
                "BCODE_TEST_EXA_EXPLICIT_REFERENCE",
                "explicit-reference-secret",
            );
        }
        let config = WebSearchConfig {
            provider: Some(EXA_PROVIDER_ID.to_owned()),
            providers: WebSearchProviderConfig {
                exa: ProviderConfig {
                    api_key: Some(SecretRef::Env {
                        name: "BCODE_TEST_EXA_EXPLICIT_REFERENCE".to_owned(),
                    }),
                },
                ..WebSearchProviderConfig::default()
            },
            ..WebSearchConfig::default()
        };
        let keys = configured_exa(Some("explicit-reference-secret"));
        let credentials = provider_credentials(&keys);
        let status = status_response(&config, &credentials);
        unsafe {
            std::env::remove_var("BCODE_TEST_EXA_EXPLICIT_REFERENCE");
        }
        assert!(status.search.available);
        assert_eq!(
            status.search.credential_source.as_deref(),
            Some("explicit_reference")
        );
        assert!(
            !serde_json::to_string(&status)
                .expect("status encodes")
                .contains("explicit-reference-secret")
        );
    }

    #[test]
    fn exa_uses_the_configured_reference_then_the_stored_key_then_the_environment() {
        const REFERENCE: &str = "BCODE_TEST_EXA_PRECEDENCE_REFERENCE";
        let _env = ExaEnvGuard::set(Some("environment-key"));
        let config = ProviderConfig {
            api_key: Some(SecretRef::Env {
                name: REFERENCE.to_owned(),
            }),
        };
        let stored = provider_credentials(&configured_exa(Some("stored-key")));
        let none = provider_credentials(&configured_exa(None));

        unsafe { std::env::set_var(REFERENCE, "referenced-key") };
        let referenced = stored.exa_key(&config);
        unsafe { std::env::remove_var(REFERENCE) };

        assert_eq!(referenced.expect("reference"), "referenced-key");
        assert_eq!(stored.exa_key(&config).expect("stored"), "stored-key");
        assert_eq!(none.exa_key(&config).expect("fallback"), "environment-key");
    }

    #[test]
    fn auto_prefers_a_chosen_exa_key_but_not_one_from_the_environment() {
        let config = WebSearchConfig::default();
        let mut keys = ConfiguredKeys::default();
        keys.0.insert("brave".to_owned(), "brave-key".to_owned());
        {
            let _env = ExaEnvGuard::set(Some("environment-key"));
            let credentials = provider_credentials(&keys);
            let configured = configured_search_providers(&config, &credentials);
            assert_eq!(configured[..2], ["brave", "exa"]);
            assert_eq!(
                search_provider(None, &config, &credentials).expect("provider"),
                "brave"
            );
        }
        keys.0.insert("exa".to_owned(), "exa-key".to_owned());
        let credentials = provider_credentials(&keys);
        assert_eq!(
            search_provider(None, &config, &credentials).expect("provider"),
            "exa"
        );
    }

    #[test]
    fn the_fetch_schema_says_where_page_content_goes() {
        let definition = fetch_tool_definition();
        let properties = &definition.input_schema["properties"];
        for field in ["prompt", "provider"] {
            let description = properties[field]["description"].as_str().expect("text");
            assert!(description.contains("page content"), "{field}");
            assert!(description.contains("Gemini"), "{field}");
            assert!(description.contains("none"), "{field}");
        }
        assert!(definition.description.contains("r.jina.ai"));
    }

    #[test]
    fn conventional_exa_environment_fallback_is_available_and_redacted() {
        let _env = ExaEnvGuard::set(Some("environment-fallback-secret"));
        let config = WebSearchConfig {
            provider: Some(EXA_PROVIDER_ID.to_owned()),
            ..WebSearchConfig::default()
        };
        let keys = configured_exa(None);
        let credentials = provider_credentials(&keys);
        let status = status_response(&config, &credentials);
        assert!(status.search.available);
        assert_eq!(
            status.search.credential_source.as_deref(),
            Some("environment_fallback")
        );
        let encoded = serde_json::to_string(&status).expect("status encodes");
        assert!(!encoded.contains("environment-fallback-secret"));
    }

    #[test]
    fn web_tools_emit_mapped_request_contributions() {
        assert_eq!(
            web_request_schema("web.search"),
            Some(WEB_SEARCH_REQUEST_SCHEMA)
        );
        assert_eq!(
            web_request_schema("web.fetch"),
            Some(WEB_FETCH_REQUEST_SCHEMA)
        );
        assert_eq!(
            web_request_schema("web.status"),
            Some(WEB_STATUS_REQUEST_SCHEMA)
        );
        assert_eq!(
            web_request_schema("web.inspect"),
            Some(WEB_INSPECT_REQUEST_SCHEMA)
        );
        assert_eq!(web_request_schema("unknown"), None);
    }

    #[test]
    fn web_catalog_preparation_accepts_missing_url_and_preserves_read_only_tools() {
        for definition in [
            search_tool_definition(),
            fetch_tool_definition(),
            status_tool_definition(),
            inspect_tool_definition(),
        ] {
            let request = bcode_tool::ToolPreparationRequest {
                invocation: bcode_tool::ToolInvocationDescriptor {
                    invocation_id: "catalog".to_owned(),
                    tool_name: definition.name.clone(),
                    arguments: serde_json::Value::Null,
                },
                host_context: Vec::new(),
            };
            let policy = web_policy_operation(&request, &definition).expect("catalog web policy");
            assert_eq!(policy.requires_permission, definition.name == "web.fetch");
            if definition.name != "web.fetch" {
                assert_eq!(
                    policy.operation,
                    bcode_plugin_sdk::ToolPolicyOperation::ReadOnly
                );
            }
        }
    }

    #[test]
    fn web_owner_prepares_fetch_url_without_generic_extractors() {
        let definition = fetch_tool_definition();
        let request = bcode_tool::ToolPreparationRequest {
            invocation: bcode_tool::ToolInvocationDescriptor {
                invocation_id: "call".to_owned(),
                tool_name: definition.name.clone(),
                arguments: serde_json::json!({"url": "https://example.com/page"}),
            },
            host_context: Vec::new(),
        };
        let policy = web_policy_operation(&request, &definition).expect("web policy");
        assert!(policy.requires_permission);
        assert_eq!(
            policy.operation,
            bcode_plugin_sdk::ToolPolicyOperation::Web {
                url: Some("https://example.com/page".to_owned()),
            }
        );
    }

    #[test]
    fn progress_uses_neutral_invocation_lifecycle_contract() {
        let event = progress_lifecycle_event("web-call", 6, "searching".to_owned());
        let encoded = serde_json::to_vec(&event).expect("lifecycle should encode");
        let decoded: ToolInvocationLifecycleEvent =
            serde_json::from_slice(&encoded).expect("lifecycle should decode");
        assert_eq!(decoded.invocation_id, "web-call");
        assert_eq!(decoded.sequence, 6);
        assert_eq!(decoded.stage, ToolInvocationLifecycleStage::Progress);
        assert_eq!(decoded.message.as_deref(), Some("searching"));
    }

    #[test]
    fn web_search_output_is_usable_without_presentation_events() {
        let response = search_tool_response(
            &SearchResponse {
                query: "rust".to_string(),
                provider: "test".to_string(),
                results: vec![SearchResult {
                    title: "Rust".to_string(),
                    url: "https://www.rust-lang.org/".to_string(),
                    snippet: "A language empowering everyone".to_string(),
                    published: None,
                    source: Some("example".to_string()),
                }],
                partial: false,
                message: Some("ok".to_string()),
            },
            "test-search",
        );

        assert!(!response.is_error);
        assert!(response.output.contains("\"query\": \"rust\""));
        assert!(response.output.contains("Rust"));
        assert!(response.output.contains("https://www.rust-lang.org/"));
        assert!(response.result.is_some());
    }

    #[test]
    fn web_fetch_output_is_usable_without_presentation_events() {
        let response = json_tool_response_with_artifact(
            &FetchResponse {
                url: "https://example.com".to_string(),
                final_url: "https://example.com/".to_string(),
                status: 200,
                title: Some("Example".to_string()),
                content_type: Some("text/html".to_string()),
                text: "Example Domain".to_string(),
                markdown: None,
                truncated: false,
                rendered: false,
                fallback_used: "none".to_string(),
                content_format: "text".to_string(),
                extraction: "plain".to_string(),
                prompt: None,
                prompt_response: None,
                notes: Vec::new(),
            },
            "test-fetch",
            "fetch",
            WEB_FETCH_RESULT_SCHEMA,
            "Fetched page",
        );

        assert!(!response.is_error);
        assert!(response.output.contains("https://example.com"));
        assert!(response.output.contains("Example Domain"));
        assert!(response.result.is_some());
    }

    #[test]
    fn html_text_removes_tags_and_decodes_common_entities() {
        assert_eq!(
            html_text("<h1>Rust &amp; Bcode</h1><p>A&nbsp;test</p>"),
            "# Rust & Bcode # A test"
        );
    }

    #[test]
    fn html_document_prefers_article_and_removes_noise() {
        let html = r"
            <html><head><title>Doc title</title></head>
            <body><nav>menu</nav><article><h1>Heading</h1><p>Body &amp; text</p></article></body></html>
        ";
        let (title, text, markdown) = html_document_text(html);
        assert_eq!(title.as_deref(), Some("Doc title"));
        assert!(text.contains("# Heading"));
        assert!(text.contains("Body & text"));
        assert!(!text.contains("menu"));
        assert!(markdown.is_some());
    }

    #[test]
    fn html_document_chooses_longer_article_content() {
        let html = r"
            <body>
                <article><p>short</p></article>
                <article><h2>Useful</h2><p>This is the detailed content agents need.</p></article>
            </body>
        ";
        let (_title, text, _markdown) = html_document_text(html);
        assert!(text.contains("Useful"));
        assert!(text.contains("detailed content"));
    }

    #[test]
    fn html_markdown_preserves_links_and_table_cells() {
        let markdown = html_to_markdown(
            "<p>See <a href='https://example.com'>docs</a></p><table><tr><td>A</td><td>B</td></tr></table>",
        );
        assert!(markdown.contains("https://example.com"));
        assert!(markdown.contains('A'));
        assert!(markdown.contains('B'));
    }

    #[test]
    fn validate_url_rejects_non_http_urls() {
        assert!(validate_url("file:///etc/passwd").is_err());
        assert!(validate_url("https://example.com").is_ok());
    }

    #[tokio::test]
    async fn a_body_is_received_only_up_to_the_byte_limit() {
        use std::io::{Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().expect("accept");
            let mut buffer = [0_u8; 8 * 1024];
            let _ = socket.read(&mut buffer);
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000000000000\r\n\r\n0123456789");
            // The rest of the body never comes; wait until the client hangs up.
            let _ = socket.read(&mut buffer);
        });
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .expect("client");
        let response = client
            .get(format!("http://{address}/"))
            .send()
            .await
            .expect("response");
        let (body, truncated) = read_body_prefix(response, 4)
            .await
            .expect("the first bytes suffice");
        assert_eq!(body, b"0123");
        assert!(truncated);
    }

    #[test]
    fn auto_selection_drops_exa_options_for_another_provider() {
        let mut request = SearchRequest {
            query: "q".to_owned(),
            provider: Some("auto".to_owned()),
            max_results: None,
            site: None,
            freshness: None,
            region: None,
            safe_search: None,
            timeout_ms: None,
            provider_options: Some(serde_json::json!({"category": "news"})),
        };
        adapt_provider_options(&mut request, "brave").expect("auto adapts to selected provider");
        assert_eq!(request.provider_options, None);

        request.provider = Some("brave".to_owned());
        request.provider_options = Some(serde_json::json!({"category": "news"}));
        assert!(adapt_provider_options(&mut request, "brave").is_err());
    }

    #[test]
    fn blank_generic_fields_are_absent_after_normalization() {
        let mut request = SearchRequest {
            query: "q".to_owned(),
            provider: Some(String::new()),
            max_results: None,
            site: Some("  ".to_owned()),
            freshness: Some(String::new()),
            region: Some(String::new()),
            safe_search: Some(String::new()),
            timeout_ms: None,
            provider_options: None,
        };
        normalize_search_request(&mut request);
        assert_eq!(request.provider, None);
        assert_eq!(request.site, None);
        assert_eq!(request.freshness, None);
        assert_eq!(request.region, None);
        assert_eq!(request.safe_search, None);
    }

    #[test]
    fn auto_provider_uses_best_effort_fallback_by_default() {
        let _env = ExaEnvGuard::set(None);
        let keys = configured_exa(None);
        let credentials = provider_credentials(&keys);
        let provider = search_provider(None, &WebSearchConfig::default(), &credentials)
            .expect("best-effort fallback should resolve");
        assert_eq!(provider, "duckduckgo_html");
    }

    #[test]
    fn auto_provider_can_disable_best_effort_fallback() {
        let _env = ExaEnvGuard::set(None);
        let config = WebSearchConfig {
            allow_best_effort_no_key: false,
            ..WebSearchConfig::default()
        };
        let keys = configured_exa(None);
        let credentials = provider_credentials(&keys);
        assert!(search_provider(None, &config, &credentials).is_err());
    }

    #[test]
    fn explicit_provider_names_are_validated() {
        assert_eq!(
            search_provider(
                Some("exa"),
                &WebSearchConfig::default(),
                &provider_credentials(&configured_exa(None)),
            )
            .expect("exa"),
            "exa"
        );
        assert!(
            search_provider(
                Some("unknown-provider"),
                &WebSearchConfig::default(),
                &provider_credentials(&configured_exa(None)),
            )
            .is_err()
        );
    }

    #[test]
    fn auto_provider_prefers_configured_exa() {
        let config = WebSearchConfig::default();
        let keys = configured_exa(Some("test-only"));
        let credentials = provider_credentials(&keys);
        assert_eq!(
            search_provider(None, &config, &credentials).expect("exa"),
            "exa"
        );
        let status = status_response(&config, &credentials);
        assert_eq!(status.search.provider.as_deref(), Some("exa"));
        assert!(
            status
                .search
                .configured_providers
                .contains(&"exa".to_string())
        );
    }

    #[test]
    fn status_reports_configured_exa_without_exposing_key() {
        let config = WebSearchConfig {
            provider: Some("exa".to_string()),
            ..WebSearchConfig::default()
        };
        let keys = configured_exa(Some("status-test-secret"));
        let credentials = provider_credentials(&keys);
        let status = status_response(&config, &credentials);
        assert_eq!(status.search.provider.as_deref(), Some("exa"));
        assert!(status.search.available);
        assert_eq!(status.search.quality, "configured_api");
        let encoded = serde_json::to_string(&status).expect("status encodes");
        assert!(!encoded.contains("status-test-secret"));
    }

    #[test]
    fn status_reports_explicit_exa_missing_key_without_claiming_availability() {
        let config = WebSearchConfig {
            provider: Some("exa".to_string()),
            ..WebSearchConfig::default()
        };
        let keys = configured_exa(None);
        let credentials = provider_credentials(&keys);
        let status = status_response(&config, &credentials);
        assert_eq!(status.search.provider.as_deref(), Some("exa"));
        assert!(!status.search.available);
        assert_eq!(status.search.quality, "unavailable");
        assert!(
            status
                .search
                .configured_providers
                .iter()
                .all(|provider| provider != "exa")
        );
        assert!(
            status
                .search
                .recommended
                .iter()
                .any(|message| { message.contains("bcode auth login exa") })
        );
    }

    #[test]
    fn explicit_perplexity_provider_is_accepted_without_credentials() {
        let keys = configured_exa(None);
        let credentials = provider_credentials(&keys);
        let provider = search_provider(
            Some("perplexity"),
            &WebSearchConfig::default(),
            &credentials,
        )
        .expect("perplexity provider");
        assert_eq!(provider, "perplexity");
    }

    #[test]
    fn duckduckgo_html_parser_extracts_results() {
        let html = r#"
            <a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fdocs&amp;rut=x">Example &amp; Docs</a>
            <a class="result__snippet">Useful <b>snippet</b></a>
        "#;
        let results = parse_duckduckgo_html_results(html);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].url, "https://example.com/docs");
        assert_eq!(results[0].title, "Example & Docs");
        assert_eq!(results[0].snippet, "Useful snippet");
    }

    #[test]
    fn status_reports_default_search_and_fetch_capabilities() {
        let keys = configured_exa(None);
        let status = status_response(&WebSearchConfig::default(), &provider_credentials(&keys));
        assert!(status.search.available);
        assert_eq!(status.search.provider.as_deref(), Some("duckduckgo_html"));
        assert_eq!(status.search.quality, "best_effort");
        assert!(status.fetch.fallbacks.contains(&"jina_reader".to_string()));
    }

    #[test]
    fn jina_reader_url_wraps_original_url() {
        assert_eq!(
            jina_reader_url(&Endpoints::default().jina, "https://example.com/docs"),
            "https://r.jina.ai/http://https://example.com/docs"
        );
    }

    #[test]
    fn inspect_recommends_specialized_tools_for_developer_resources() {
        let github = inspect_url("https://github.com/bmorphism/bcode").expect("github url");
        assert_eq!(github.kind, "git_repository");
        assert_eq!(github.recommended_tool.as_deref(), Some("git.clone"));

        let pdf = inspect_url("https://example.com/paper.pdf").expect("pdf url");
        assert_eq!(pdf.kind, "pdf");
        assert_eq!(pdf.recommended_tool.as_deref(), Some("document.extract"));

        let youtube = inspect_url("https://youtu.be/example").expect("youtube url");
        assert_eq!(youtube.kind, "youtube_video");
        assert_eq!(
            youtube.recommended_tool.as_deref(),
            Some("media.transcript")
        );
    }
    #[test]
    fn model_native_search_uses_nested_service_and_decodes_response() {
        let cancellation = bcode_plugin_sdk::ServiceCancellation::default();
        let bridge = ServiceBridge::new(
            Some(test_model_native_bridge),
            std::ptr::null_mut(),
            cancellation,
        );
        let response = search_model_native(
            &SearchRequest {
                query: "rust".to_string(),
                provider: Some("model_native".to_string()),
                max_results: Some(3),
                site: None,
                freshness: None,
                region: None,
                safe_search: None,
                timeout_ms: None,
                provider_options: None,
            },
            &bridge,
            "call-native",
            &serde_json::json!({
                "model_provider_route_id": "test-provider-route"
            }),
        )
        .expect("model-native nested service succeeds");

        assert_eq!(response.provider, "provider-native");
        assert_eq!(response.results.len(), 1);
        assert_eq!(response.results[0].title, "Rust");
    }

    #[test]
    fn model_native_search_without_provider_route_is_unavailable() {
        let bridge = ServiceBridge::new(
            Some(test_model_native_bridge),
            std::ptr::null_mut(),
            bcode_plugin_sdk::ServiceCancellation::default(),
        );
        let request = serde_json::from_value::<SearchRequest>(json!({"query": "rust"}))
            .expect("search request");
        let error = search_model_native(&request, &bridge, "call-native", &json!({}))
            .expect_err("missing provider must not dispatch a service request");
        assert!(matches!(error, WebError::InvalidRequest(_)));
    }

    extern "C" fn test_model_native_bridge(
        request_ptr: *const u8,
        request_len: usize,
        output_ptr: *mut u8,
        output_capacity: usize,
        output_len: *mut usize,
        _user_data: *mut std::ffi::c_void,
    ) -> i32 {
        let request = unsafe { std::slice::from_raw_parts(request_ptr, request_len) };
        let request: ServiceBridgeRequest =
            serde_json::from_slice(request).expect("bridge request decodes");
        let ServiceBridgeRequest::InvokeService(request) = request;
        assert_eq!(request.invocation_id, "call-native");
        assert_eq!(request.route_id.as_deref(), Some("test-provider-route"));
        assert_eq!(
            request.interface_id,
            bcode_model::contract::INTERFACE_ID_STR
        );
        assert_eq!(
            request.operation,
            bcode_model::contract::OP_NATIVE_WEB_SEARCH.as_str()
        );
        let payload: NativeWebSearchRequest =
            serde_json::from_value(request.payload).expect("provider contract request decodes");
        assert_eq!(payload.query, "rust");
        assert_eq!(payload.max_results, Some(3));
        let response = ServiceBridgeResponse::Service(ToolInvocationServiceResolution::Responded {
            payload: serde_json::json!({
                "provider": "provider-native",
                "results": [{
                    "title": "Rust",
                    "url": "https://www.rust-lang.org/",
                    "snippet": "Rust language"
                }],
                "partial": false
            }),
        });
        let encoded = serde_json::to_vec(&response).expect("bridge response encodes");
        assert!(encoded.len() <= output_capacity);
        unsafe {
            std::ptr::copy_nonoverlapping(encoded.as_ptr(), output_ptr, encoded.len());
            *output_len = encoded.len();
        }
        bcode_plugin_sdk::SERVICE_BRIDGE_STATUS_OK
    }
}
