#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Provider registry and forwarding primitives for brouter.

mod answer;
mod anthropic;
mod chat_input;
#[cfg(test)]
mod conversation_tests;
mod openai_codex;
mod sse;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use brouter_api_models::{ChatCompletionRequest, EmbeddingsRequest, ReasoningEffort};
use brouter_catalog_models::{MetadataProvenance, MetadataSource};
use brouter_config_models::{BrouterConfig, ProviderConfig, ProviderKind};
use brouter_introspection_models::{
    AccountSnapshot, AccountStatus, CatalogModel, IntrospectionRequest, IntrospectionSnapshot,
    IntrospectionWarning, MetadataField, ModelCatalogSnapshot, ModelMetadataFields, ResourceKind,
    ResourcePool, ResourceScope, ResourceSelector, ResourceUnit, SnapshotSource,
};
use brouter_provider_models::{ModelCapability, ProviderId, RouteableModel};
use bytes::Bytes;
use futures_util::{StreamExt, TryStreamExt, stream};
use serde_json::{Value, json};
use thiserror::Error;

use crate::answer::{ByteStream, openai_error_body, openai_stream};

/// Registry of configured upstream providers.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProviderRegistry {
    providers: BTreeMap<ProviderId, ProviderConfig>,
}

impl ProviderRegistry {
    /// Builds a registry from loaded configuration.
    #[must_use]
    pub fn from_config(config: &BrouterConfig) -> Self {
        let providers = config
            .providers
            .iter()
            .map(|(id, provider)| (ProviderId::new(id.clone()), provider.clone()))
            .collect();
        Self { providers }
    }

    /// Returns the number of configured providers.
    #[must_use]
    pub fn len(&self) -> usize {
        self.providers.len()
    }

    /// Returns true when no providers are configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }

    fn provider(&self, id: &ProviderId) -> Option<&ProviderConfig> {
        self.providers.get(id)
    }

    /// Returns configured provider IDs.
    #[must_use]
    pub fn provider_ids(&self) -> Vec<ProviderId> {
        self.providers.keys().cloned().collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthHeader {
    Bearer,
}

/// Client used to forward requests to upstream providers.
///
/// Forwarding to or introspecting an `OpenAI` Codex provider refreshes an
/// expiring access token and writes the new credentials to the sshenv vault.
/// Concurrent refreshes are not coordinated, so one can fail with
/// [`ProviderError::Auth`].
#[derive(Debug, Clone)]
pub struct ProviderClient {
    http: reqwest::Client,
}

impl Default for ProviderClient {
    fn default() -> Self {
        Self::new()
    }
}

impl ProviderClient {
    /// Creates a provider client.
    ///
    /// # Panics
    ///
    /// Panics when the underlying HTTP client cannot be initialized, for
    /// example because no TLS backend is available.
    #[must_use]
    pub fn new() -> Self {
        Self {
            http: reqwest::Client::new(),
        }
    }

    /// Fetches generic live introspection metadata for a provider.
    ///
    /// # Errors
    ///
    /// Returns an error when the provider is missing, required configuration is
    /// missing, authentication is unavailable, or a catalog, account, or token
    /// refresh HTTP request fails. Failed `OpenAI` Codex usage requests are not
    /// errors; if no usage data is obtained, the snapshot carries a warning.
    ///
    /// # Panics
    ///
    /// Panics when an `OpenAI` Codex usage payload contains a timestamp too large
    /// to be represented as a [`Duration`].
    pub async fn introspect(
        &self,
        registry: &ProviderRegistry,
        provider_id: &ProviderId,
        request: IntrospectionRequest,
    ) -> Result<IntrospectionSnapshot, ProviderError> {
        let provider =
            registry
                .provider(provider_id)
                .ok_or_else(|| ProviderError::UnknownProvider {
                    provider_id: provider_id.to_string(),
                })?;
        match provider.kind() {
            ProviderKind::OpenAiCompatible => {
                self.openai_compatible_introspection(provider_id, provider, request)
                    .await
            }
            ProviderKind::Anthropic => {
                self.anthropic_introspection(provider_id, provider, request)
                    .await
            }
            ProviderKind::OpenaiCodex => {
                openai_codex::introspect(&self.http, provider_id, provider, request).await
            }
        }
    }

    /// Forwards a chat completion request to the selected upstream model.
    ///
    /// A non-success upstream status is returned as a [`ProviderResponse`], not
    /// as an error.
    ///
    /// Do not set `stream` on the request, or an OpenAI-compatible upstream
    /// answers with an event stream, which is an error here.
    ///
    /// Anthropic and `OpenAI` Codex requests are rebuilt. What they cannot
    /// express is an error, unless the provider's `omit_request_fields` names
    /// the field. Hints that do not change what the answer may be, such as
    /// `seed` or `user`, are left out. For Anthropic, `temperature` is left out
    /// while thinking is enabled, and `max_tokens` defaults to the output limit
    /// in the metadata of the model. For `OpenAI` Codex, output limits are left
    /// out with a warning in the log. `reasoning_effort` enables thinking only if the output
    /// limit leaves room for it and Anthropic allows it with the tool use of
    /// the request. [`sent_controls`] tells what is sent.
    ///
    /// # Errors
    ///
    /// Returns an error when the selected provider is missing, lacks required
    /// configuration, cannot express the request, its credentials cannot be
    /// resolved or refreshed, the HTTP request fails or times out, or the
    /// upstream answer is unreadable or incomplete.
    pub async fn chat_completions(
        &self,
        registry: &ProviderRegistry,
        model: &RouteableModel,
        request: &ChatCompletionRequest,
    ) -> Result<ProviderResponse, ProviderError> {
        let provider = provider_for(registry, model)?;
        match provider.kind() {
            ProviderKind::OpenAiCompatible => {
                let response = self
                    .openai_compatible_chat_completions(
                        provider,
                        model,
                        request,
                        RequestTimeoutScope::FullResponse,
                    )
                    .await?;
                buffered_provider_response(response, None).await
            }
            ProviderKind::Anthropic => {
                self.anthropic_chat_completions(provider, model, request)
                    .await
            }
            ProviderKind::OpenaiCodex => {
                openai_codex::chat_completions(&self.http, provider, model, request).await
            }
        }
    }

    /// Forwards a chat completion request, giving up options the provider
    /// cannot express.
    ///
    /// If [`Self::chat_completions`] cannot translate the request, it is sent
    /// again without `response_format`. This suits internal requests, such as
    /// those to an LLM judge, for which it is only a hint.
    ///
    /// # Errors
    ///
    /// Returns an error in the cases of [`Self::chat_completions`].
    pub async fn chat_completions_best_effort(
        &self,
        registry: &ProviderRegistry,
        model: &RouteableModel,
        request: &ChatCompletionRequest,
    ) -> Result<ProviderResponse, ProviderError> {
        match self.chat_completions(registry, model, request).await {
            Err(ProviderError::UnsupportedRequest { .. }) => {
                let mut request = request.clone();
                request.response_format = None;
                self.chat_completions(registry, model, &request).await
            }
            result => result,
        }
    }

    /// Forwards a chat completion request and returns the response as a stream.
    ///
    /// This is used for streaming responses where the server must proxy the
    /// upstream byte stream without buffering it first. OpenAI-compatible bytes
    /// are passed through unchanged. Successful Anthropic and `OpenAI` Codex
    /// streams are converted to OpenAI-style server-sent events, with the usage
    /// in a chunk of its own at the end. If such an answer fails or breaks off,
    /// the stream yields an `error` event and then an error, and no `[DONE]`.
    ///
    /// Requests are translated as in [`Self::chat_completions`]. Set `stream`
    /// on the request, which only an OpenAI-compatible upstream reads.
    ///
    /// The configured timeout limits only the wait for the initial response. A
    /// non-success upstream status is returned in the
    /// [`ProviderStreamResponse`], not as an error, and its stream then holds
    /// one JSON error body.
    ///
    /// # Errors
    ///
    /// Returns an error when the selected provider is missing, lacks required
    /// configuration, cannot express the request, its credentials cannot be
    /// resolved or refreshed, or the HTTP request fails or times out.
    pub async fn chat_completions_response(
        &self,
        registry: &ProviderRegistry,
        model: &RouteableModel,
        request: &ChatCompletionRequest,
    ) -> Result<ProviderStreamResponse, ProviderError> {
        let provider = provider_for(registry, model)?;
        match provider.kind() {
            ProviderKind::OpenAiCompatible => {
                let response = self
                    .openai_compatible_chat_completions(
                        provider,
                        model,
                        request,
                        RequestTimeoutScope::InitialResponse,
                    )
                    .await?;
                if !response.status().is_success() {
                    return error_stream_response(response, provider).await;
                }
                Ok(ProviderStreamResponse {
                    status: response.status().as_u16(),
                    stream: byte_stream(response),
                })
            }
            ProviderKind::Anthropic => {
                let response = self
                    .send_anthropic_request(
                        provider,
                        model,
                        request,
                        RequestTimeoutScope::InitialResponse,
                    )
                    .await?;
                if !response.status().is_success() {
                    return error_stream_response(response, provider).await;
                }
                Ok(ProviderStreamResponse {
                    status: response.status().as_u16(),
                    stream: openai_stream(
                        byte_stream(response),
                        anthropic::Decoder::default(),
                        model.upstream_model.clone(),
                    ),
                })
            }
            ProviderKind::OpenaiCodex => {
                openai_codex::chat_completions_response(&self.http, provider, model, request).await
            }
        }
    }

    /// Forwards an embeddings request to an OpenAI-compatible upstream.
    ///
    /// A non-success upstream status is returned as a [`ProviderResponse`], not
    /// as an error.
    ///
    /// # Errors
    ///
    /// Returns an error when the selected provider is missing, unsupported,
    /// lacks required configuration, its API key cannot be resolved, or the
    /// HTTP request fails or times out.
    pub async fn embeddings(
        &self,
        registry: &ProviderRegistry,
        model: &RouteableModel,
        request: &EmbeddingsRequest,
    ) -> Result<ProviderResponse, ProviderError> {
        let provider = provider_for(registry, model)?;
        match provider.kind() {
            ProviderKind::OpenAiCompatible => {
                let response = self
                    .openai_compatible_embeddings(provider, model, request)
                    .await?;
                buffered_provider_response(response, None).await
            }
            ProviderKind::Anthropic => Err(ProviderError::UnsupportedProviderKind {
                provider_id: model.provider.to_string(),
                kind: "anthropic embeddings".to_string(),
            }),
            ProviderKind::OpenaiCodex => Err(ProviderError::UnsupportedProviderKind {
                provider_id: model.provider.to_string(),
                kind: "openai-codex embeddings".to_string(),
            }),
        }
    }

    async fn openai_compatible_introspection(
        &self,
        provider_id: &ProviderId,
        provider: &ProviderConfig,
        request: IntrospectionRequest,
    ) -> Result<IntrospectionSnapshot, ProviderError> {
        let base_url =
            provider
                .base_url
                .as_deref()
                .ok_or_else(|| ProviderError::MissingBaseUrl {
                    provider_id: provider_id.to_string(),
                })?;
        let catalog_url = format!("{}/models", base_url.trim_end_matches('/'));
        let catalog = if request.include_catalog {
            Some(
                self.fetch_openai_compatible_catalog(provider_id, provider, &catalog_url)
                    .await?,
            )
        } else {
            None
        };
        let account = if request.include_account && is_openrouter_provider(provider_id, base_url) {
            Some(
                self.fetch_openrouter_account(provider_id, provider, base_url)
                    .await?,
            )
        } else {
            None
        };
        let warnings = if request.include_account && account.is_none() {
            vec![IntrospectionWarning::new(
                "account_unsupported",
                "OpenAI-compatible account introspection is only implemented for OpenRouter-compatible /auth/key endpoints",
            )]
        } else {
            Vec::new()
        };
        Ok(IntrospectionSnapshot {
            provider: provider_id.clone(),
            fetched_at_ms: unix_millis(),
            source: SnapshotSource::provider_api(catalog_url),
            catalog,
            account,
            warnings,
        })
    }

    async fn fetch_openai_compatible_catalog(
        &self,
        provider_id: &ProviderId,
        provider: &ProviderConfig,
        url: &str,
    ) -> Result<ModelCatalogSnapshot, ProviderError> {
        let value = self
            .get_provider_json(provider_id, provider, url, AuthHeader::Bearer)
            .await?;
        Ok(openai_compatible_catalog(&value))
    }

    async fn fetch_openrouter_account(
        &self,
        provider_id: &ProviderId,
        provider: &ProviderConfig,
        base_url: &str,
    ) -> Result<AccountSnapshot, ProviderError> {
        let url = format!("{}/auth/key", base_url.trim_end_matches('/'));
        let value = self
            .get_provider_json(provider_id, provider, &url, AuthHeader::Bearer)
            .await?;
        Ok(openrouter_account_snapshot(provider_id, &value))
    }

    async fn get_provider_json(
        &self,
        provider_id: &ProviderId,
        provider: &ProviderConfig,
        url: &str,
        auth_header: AuthHeader,
    ) -> Result<Value, ProviderError> {
        let mut builder = self.http.get(url);
        if let Some(timeout) = provider_timeout(provider) {
            builder = builder.timeout(timeout);
        }
        if let Some(api_key_env) = &provider.api_key_env {
            let api_key = resolve_api_key_from_provider(provider, api_key_env).map_err(|e| {
                ProviderError::Auth {
                    provider_id: provider_id.to_string(),
                    message: e,
                }
            })?;
            builder = match auth_header {
                AuthHeader::Bearer => builder.bearer_auth(api_key),
            };
        }
        let response = builder.send().await?;
        let status = response.status();
        let body = response.text().await?;
        if !status.is_success() {
            return Err(ProviderError::Introspection {
                provider_id: provider_id.to_string(),
                message: format!("GET {url} returned {status}: {body}"),
            });
        }
        Ok(serde_json::from_str::<Value>(&body).unwrap_or(Value::String(body)))
    }

    async fn anthropic_introspection(
        &self,
        provider_id: &ProviderId,
        provider: &ProviderConfig,
        request: IntrospectionRequest,
    ) -> Result<IntrospectionSnapshot, ProviderError> {
        let base_url = provider
            .base_url
            .as_deref()
            .unwrap_or("https://api.anthropic.com/v1");
        let url = format!("{}/models", base_url.trim_end_matches('/'));
        if !request.include_catalog {
            return Ok(empty_introspection_snapshot(provider_id, &url));
        }
        let mut builder = self
            .http
            .get(&url)
            .header("anthropic-version", "2023-06-01");
        if let Some(timeout) = provider_timeout(provider) {
            builder = builder.timeout(timeout);
        }
        if let Some(api_key_env) = &provider.api_key_env {
            let api_key = resolve_api_key_from_provider(provider, api_key_env).map_err(|e| {
                ProviderError::Auth {
                    provider_id: provider_id.to_string(),
                    message: e,
                }
            })?;
            builder = builder.header("x-api-key", api_key);
        }
        let response = builder.send().await?;
        let status = response.status();
        let body = response.text().await?;
        if !status.is_success() {
            return Err(ProviderError::Introspection {
                provider_id: provider_id.to_string(),
                message: format!("GET /models returned {status}: {body}"),
            });
        }
        let value = serde_json::from_str::<Value>(&body).unwrap_or(Value::String(body));
        Ok(IntrospectionSnapshot {
            provider: provider_id.clone(),
            fetched_at_ms: unix_millis(),
            source: SnapshotSource::provider_api(url),
            catalog: Some(partial_model_catalog(&value)),
            account: None,
            warnings: vec![IntrospectionWarning::new(
                "partial_catalog",
                "Anthropic model list does not expose context/pricing in the generic adapter",
            )],
        })
    }

    async fn anthropic_chat_completions(
        &self,
        provider: &ProviderConfig,
        model: &RouteableModel,
        request: &ChatCompletionRequest,
    ) -> Result<ProviderResponse, ProviderError> {
        let response = self
            .send_anthropic_request(provider, model, request, RequestTimeoutScope::FullResponse)
            .await?;
        let is_success = response.status().is_success();
        let mut response = buffered_provider_response(response, None).await?;
        if is_success {
            response.body = anthropic::response_to_openai(&response.body, &model.upstream_model)
                .ok_or_else(unreadable_answer)?;
        }
        Ok(response)
    }

    async fn send_anthropic_request(
        &self,
        provider: &ProviderConfig,
        model: &RouteableModel,
        request: &ChatCompletionRequest,
        timeout_scope: RequestTimeoutScope,
    ) -> Result<reqwest::Response, ProviderError> {
        let base_url = provider
            .base_url
            .as_deref()
            .unwrap_or("https://api.anthropic.com/v1");
        let url = format!("{}/messages", base_url.trim_end_matches('/'));
        let stream = timeout_scope == RequestTimeoutScope::InitialResponse;
        let body = anthropic_request_body(provider, model, request, stream)?;
        let mut request_builder = self
            .http
            .post(url)
            .header("anthropic-version", "2023-06-01")
            .json(&body);
        if let Some(api_key_env) = &provider.api_key_env {
            let api_key = resolve_api_key_from_provider(provider, api_key_env).map_err(|e| {
                ProviderError::Auth {
                    provider_id: model.provider.to_string(),
                    message: e,
                }
            })?;
            request_builder = request_builder.header("x-api-key", api_key);
        }
        send_provider_request(request_builder, provider, timeout_scope).await
    }

    async fn openai_compatible_chat_completions(
        &self,
        provider: &ProviderConfig,
        model: &RouteableModel,
        request: &ChatCompletionRequest,
        timeout_scope: RequestTimeoutScope,
    ) -> Result<reqwest::Response, ProviderError> {
        let base_url =
            provider
                .base_url
                .as_deref()
                .ok_or_else(|| ProviderError::MissingBaseUrl {
                    provider_id: model.provider.to_string(),
                })?;
        let url = format!("{}/chat/completions", base_url.trim_end_matches('/'));
        let upstream_request = openai_compatible_request_body(provider, model, request);

        let request_body =
            serde_json::to_string(&upstream_request).unwrap_or_else(|_| "{}".to_string());
        // Structured logging: request initiated
        tracing::info!(
            component = "provider",
            provider_id = %model.provider,
            provider_kind = %provider.kind().debug_name(),
            model_id = %model.id,
            upstream_model = %model.upstream_model,
            base_url = %base_url,
            request_length = request_body.len(),
            "provider request initiated"
        );

        let timer = Instant::now();
        let mut request_builder = self.http.post(url).json(&upstream_request);
        if let Some(api_key_env) = &provider.api_key_env {
            let api_key = resolve_api_key_from_provider(provider, api_key_env).map_err(|e| {
                ProviderError::Auth {
                    provider_id: model.provider.to_string(),
                    message: e,
                }
            })?;
            request_builder = request_builder.bearer_auth(api_key);
        }

        let response = send_provider_request(request_builder, provider, timeout_scope).await?;
        let elapsed_ms = u64::try_from(timer.elapsed().as_millis()).unwrap_or(u64::MAX);
        let status = response.status().as_u16();

        // Structured logging: response received
        tracing::debug!(
            component = "provider",
            provider_id = %model.provider,
            model_id = %model.id,
            status = status,
            elapsed_ms = elapsed_ms,
            "provider response received"
        );

        // Trace level: full request body for debugging
        tracing::trace!(
            component = "provider",
            provider_id = %model.provider,
            model_id = %model.id,
            upstream_model = %model.upstream_model,
            request_body = %request_body,
            "full request body"
        );
        Ok(response)
    }

    async fn openai_compatible_embeddings(
        &self,
        provider: &ProviderConfig,
        model: &RouteableModel,
        request: &EmbeddingsRequest,
    ) -> Result<reqwest::Response, ProviderError> {
        let base_url =
            provider
                .base_url
                .as_deref()
                .ok_or_else(|| ProviderError::MissingBaseUrl {
                    provider_id: model.provider.to_string(),
                })?;
        let url = format!("{}/embeddings", base_url.trim_end_matches('/'));
        let mut upstream_request = request.clone();
        upstream_request.model.clone_from(&model.upstream_model);

        let mut request_builder = self.http.post(url).json(&upstream_request);
        if let Some(timeout) = provider_timeout(provider) {
            request_builder = request_builder.timeout(timeout);
        }
        if let Some(api_key_env) = &provider.api_key_env {
            let api_key = resolve_api_key_from_provider(provider, api_key_env).map_err(|e| {
                ProviderError::Auth {
                    provider_id: model.provider.to_string(),
                    message: e,
                }
            })?;
            request_builder = request_builder.bearer_auth(api_key);
        }

        Ok(request_builder.send().await?)
    }
}

fn anthropic_request_body(
    provider: &ProviderConfig,
    model: &RouteableModel,
    request: &ChatCompletionRequest,
    stream: bool,
) -> Result<Value, ProviderError> {
    let request = chat_input::without_omitted_fields(provider, request);
    anthropic::request_body(model, &request, stream)
        .map_err(|message| unsupported_request(model, message))
}

/// Request controls that a provider gets with a request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SentControls {
    pub service_tier: Option<String>,
    pub reasoning_effort: Option<String>,
}

/// Returns the request controls that forwarding a chat completion request sends.
///
/// They can differ from those of the request, as a provider may not support them and
/// its configuration may omit or replace them. For Anthropic, the effort is that of
/// the request if it enables thinking. The result is empty if the provider is missing
/// or cannot express the request, as nothing is sent then.
#[must_use]
pub fn sent_controls(
    registry: &ProviderRegistry,
    model: &RouteableModel,
    request: &ChatCompletionRequest,
) -> SentControls {
    let Some(provider) = registry.provider(&model.provider) else {
        return SentControls::default();
    };
    let body = match provider.kind() {
        ProviderKind::OpenAiCompatible => {
            Ok(openai_compatible_request_body(provider, model, request))
        }
        ProviderKind::Anthropic => {
            anthropic_request_body(provider, model, request, false).map(|mut body| {
                if body.get("thinking").is_some() {
                    body["reasoning_effort"] = json!(request.reasoning_effort);
                }
                body
            })
        }
        ProviderKind::OpenaiCodex => openai_codex::request_body(provider, model, request),
    };
    let Ok(body) = body else {
        return SentControls::default();
    };
    let text = |value: &Value| value.as_str().map(ToOwned::to_owned);
    SentControls {
        service_tier: text(&body["service_tier"]),
        reasoning_effort: text(&body["reasoning_effort"])
            .or_else(|| text(&body["reasoning"]["effort"])),
    }
}

fn openai_compatible_request_body(
    provider: &ProviderConfig,
    model: &RouteableModel,
    request: &ChatCompletionRequest,
) -> Value {
    let mut body = serde_json::to_value(request).unwrap_or_else(|_| json!({}));
    let Some(object) = body.as_object_mut() else {
        return body;
    };
    object.insert(
        "model".to_string(),
        Value::String(model.upstream_model.clone()),
    );
    match request.reasoning_effort {
        Some(ReasoningEffort::None) => {
            object.remove("reasoning_effort");
        }
        Some(ReasoningEffort::Max) => {
            object.insert(
                "reasoning_effort".to_string(),
                Value::String("high".to_string()),
            );
        }
        Some(
            ReasoningEffort::Minimal
            | ReasoningEffort::Low
            | ReasoningEffort::Medium
            | ReasoningEffort::High,
        )
        | None => {}
    }
    if request.is_streaming()
        && !request.extra.contains_key("stream_options")
        && provider_stream_options_supported(provider)
    {
        object.insert(
            "stream_options".to_string(),
            json!({ "include_usage": true }),
        );
    }
    // Remove fields that this provider doesn't support.
    for field_name in provider.effective_omit_request_fields() {
        object.remove(&field_name);
    }
    apply_attribute_mappings(provider, model, &mut body);
    body
}

fn provider_stream_options_supported(provider: &ProviderConfig) -> bool {
    !provider
        .effective_omit_request_fields()
        .iter()
        .any(|field| field == "stream_options")
}

pub(crate) fn apply_attribute_mappings(
    provider: &ProviderConfig,
    model: &RouteableModel,
    body: &mut Value,
) {
    let Some(object) = body.as_object_mut() else {
        return;
    };
    let mappings = provider.effective_attribute_mappings();
    for (key, value) in &model.attributes {
        let Some(mapping) = mappings.get(key).and_then(|values| values.get(value)) else {
            continue;
        };
        for field in &mapping.omit_request_fields {
            object.remove(field);
        }
        for (field, field_value) in &mapping.request_fields {
            object.insert(field.clone(), field_value.clone());
        }
    }
}

fn openrouter_account_snapshot(provider_id: &ProviderId, value: &Value) -> AccountSnapshot {
    let data = value.get("data").unwrap_or(value);
    let usage = data.get("usage").and_then(value_as_f64);
    let limit = data.get("limit").and_then(value_as_f64);
    let remaining = data
        .get("limit_remaining")
        .and_then(value_as_f64)
        .or_else(|| {
            limit
                .zip(usage)
                .map(|(limit, usage)| (limit - usage).max(0.0))
        });
    let status = if data
        .get("disabled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        AccountStatus::Disabled
    } else if remaining == Some(0.0) {
        AccountStatus::Exhausted
    } else {
        AccountStatus::Available
    };
    let provenance = MetadataProvenance::new(MetadataSource::ProviderApi);
    let mut pools = Vec::new();
    if usage.is_some() || limit.is_some() || remaining.is_some() {
        pools.push(ResourcePool {
            id: "openrouter-key-credits".to_string(),
            scope: ResourceScope::Provider,
            kind: ResourceKind::MonetaryCredit,
            unit: ResourceUnit::Usd,
            remaining,
            total: limit,
            used: usage,
            refill_at_ms: None,
            reset_at_ms: None,
            expires_at_ms: None,
            applies_to: ResourceSelector {
                providers: vec![provider_id.clone()],
                ..ResourceSelector::default()
            },
            provenance,
        });
    }
    AccountSnapshot {
        account_id: data
            .get("hash")
            .or_else(|| data.get("id"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        status,
        pools,
    }
}

fn is_openrouter_provider(provider_id: &ProviderId, base_url: &str) -> bool {
    provider_id.as_str().contains("openrouter") || base_url.contains("openrouter.ai")
}

fn openai_compatible_catalog(value: &Value) -> ModelCatalogSnapshot {
    let mut catalog = ModelCatalogSnapshot::default();
    for model in model_array(value) {
        let Some(id) = model.get("id").and_then(Value::as_str) else {
            continue;
        };
        let provenance = MetadataProvenance::new(MetadataSource::ProviderApi);
        let supported_parameters = string_array(model.get("supported_parameters"));
        let mut capabilities = vec![ModelCapability::Chat];
        if supported_parameters.iter().any(|value| value == "tools") {
            capabilities.push(ModelCapability::Tools);
        }
        if supported_parameters
            .iter()
            .any(|value| value == "response_format")
        {
            capabilities.push(ModelCapability::Json);
        }
        let prompt_cost = model
            .get("pricing")
            .and_then(|pricing| pricing.get("prompt"))
            .and_then(value_as_f64)
            .filter(|cost| *cost >= 0.0)
            .map(|cost| cost * 1_000_000.0);
        let completion_cost = model
            .get("pricing")
            .and_then(|pricing| pricing.get("completion"))
            .and_then(value_as_f64)
            .filter(|cost| *cost >= 0.0)
            .map(|cost| cost * 1_000_000.0);
        catalog.models.insert(
            id.to_string(),
            CatalogModel {
                upstream_model: id.to_string(),
                aliases: Vec::new(),
                fields: ModelMetadataFields {
                    context_window: optional_field(
                        model
                            .get("context_length")
                            .or_else(|| model.get("context_window"))
                            .and_then(value_as_u32),
                        provenance.clone(),
                    ),
                    max_output_tokens: optional_field(
                        model
                            .get("top_provider")
                            .and_then(|provider| provider.get("max_completion_tokens"))
                            .or_else(|| model.get("max_output_tokens"))
                            .and_then(value_as_u32),
                        provenance.clone(),
                    ),
                    input_cost_per_million: optional_field(prompt_cost, provenance.clone()),
                    output_cost_per_million: optional_field(completion_cost, provenance.clone()),
                    capabilities: MetadataField::new(capabilities, provenance.clone()),
                    supported_parameters: MetadataField::new(supported_parameters, provenance),
                },
                raw_capabilities: BTreeMap::new(),
                raw_parameters: model
                    .as_object()
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .collect(),
            },
        );
    }
    catalog
}

fn partial_model_catalog(value: &Value) -> ModelCatalogSnapshot {
    let mut catalog = ModelCatalogSnapshot::default();
    let provenance = MetadataProvenance::new(MetadataSource::ProviderApi);
    for model in model_array(value) {
        let Some(id) = model.get("id").and_then(Value::as_str) else {
            continue;
        };
        catalog.models.insert(
            id.to_string(),
            CatalogModel {
                upstream_model: id.to_string(),
                aliases: Vec::new(),
                fields: ModelMetadataFields {
                    capabilities: MetadataField::new(
                        vec![ModelCapability::Chat],
                        provenance.clone(),
                    ),
                    ..ModelMetadataFields::default()
                },
                raw_capabilities: BTreeMap::new(),
                raw_parameters: model
                    .as_object()
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .collect(),
            },
        );
    }
    catalog
}

fn model_array(value: &Value) -> Vec<&Value> {
    value
        .get("data")
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |models| models.iter().collect())
}

fn string_array(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
}

const fn optional_field<T>(value: Option<T>, provenance: MetadataProvenance) -> MetadataField<T> {
    MetadataField { value, provenance }
}

fn value_as_f64(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|value| value.parse().ok()))
}

fn value_as_u32(value: &Value) -> Option<u32> {
    value
        .as_u64()
        .and_then(|value| u32::try_from(value).ok())
        .or_else(|| value.as_str().and_then(|value| value.parse().ok()))
}

fn empty_introspection_snapshot(provider_id: &ProviderId, endpoint: &str) -> IntrospectionSnapshot {
    IntrospectionSnapshot {
        provider: provider_id.clone(),
        fetched_at_ms: unix_millis(),
        source: SnapshotSource::provider_api(endpoint),
        catalog: None,
        account: None,
        warnings: Vec::new(),
    }
}

fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}

fn provider_timeout(provider: &ProviderConfig) -> Option<Duration> {
    provider.timeout_ms.map(Duration::from_millis)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequestTimeoutScope {
    FullResponse,
    InitialResponse,
}

pub(crate) async fn send_provider_request(
    builder: reqwest::RequestBuilder,
    provider: &ProviderConfig,
    scope: RequestTimeoutScope,
) -> Result<reqwest::Response, ProviderError> {
    let Some(timeout) = provider_timeout(provider) else {
        return Ok(builder.send().await?);
    };

    if scope == RequestTimeoutScope::FullResponse {
        return Ok(builder.timeout(timeout).send().await?);
    }

    tokio::time::timeout(timeout, builder.send())
        .await
        .map_err(|_| timeout_error(timeout))?
        .map_err(ProviderError::Http)
}

fn timeout_error(timeout: Duration) -> ProviderError {
    ProviderError::Timeout {
        timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
    }
}

/// Provider response payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderResponse {
    pub status: u16,
    /// Response body. Successful Anthropic and `OpenAI` Codex responses are
    /// converted to the `OpenAI` chat completion shape, without `usage` if the
    /// upstream reported none. A non-success body has an `OpenAI` style `error`
    /// field.
    pub body: Value,
}

/// Provider streaming response payload.
pub struct ProviderStreamResponse {
    pub status: u16,
    /// Body chunks. See [`ProviderClient::chat_completions_response`] for when
    /// they are converted from the upstream format.
    pub stream: ByteStream,
}

/// Provider forwarding error.
#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("unknown provider {provider_id}")]
    UnknownProvider { provider_id: String },
    #[error("provider {provider_id} requires base_url")]
    MissingBaseUrl { provider_id: String },
    /// Not currently returned by this crate; an API key that cannot be
    /// resolved is reported as [`ProviderError::Auth`].
    #[error("provider {provider_id} requires environment variable {env_var}")]
    MissingApiKey {
        provider_id: String,
        env_var: String,
    },
    /// The provider kind does not support the requested operation; `kind` names
    /// both, for example `anthropic embeddings`.
    #[error("provider {provider_id} kind {kind} is not implemented yet")]
    UnsupportedProviderKind { provider_id: String, kind: String },
    /// An upstream catalog or account request returned a non-success status.
    #[error("provider {provider_id} introspection failed: {message}")]
    Introspection {
        provider_id: String,
        message: String,
    },
    /// Credentials could not be resolved, refreshed, or stored.
    #[error("provider {provider_id} authentication failed: {message}")]
    Auth {
        provider_id: String,
        message: String,
    },
    /// The provider cannot express something the request asks for, or the
    /// request is malformed.
    #[error("provider {provider_id} cannot serve this request: {message}")]
    UnsupportedRequest {
        provider_id: String,
        message: String,
    },
    /// The upstream answer reported a failure, broke off or is unreadable.
    #[error("upstream answer failed: {message}")]
    Upstream {
        /// HTTP status that describes the failure.
        status: u16,
        /// Upstream error code or type.
        error_type: String,
        message: String,
    },
    /// No initial response arrived in time in
    /// [`ProviderClient::chat_completions_response`]. Other timeouts are
    /// reported as [`ProviderError::Http`].
    #[error("upstream HTTP request timed out after {timeout_ms} ms")]
    Timeout { timeout_ms: u64 },
    #[error("upstream HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
}

impl ProviderError {
    /// Returns the HTTP status with which to report this error to a client.
    #[must_use]
    pub fn status(&self) -> u16 {
        match self {
            Self::UnsupportedRequest { .. } => 400,
            Self::Upstream { status, .. } => *status,
            Self::Timeout { .. } => 504,
            Self::Http(error) if error.is_timeout() => 504,
            _ => 502,
        }
    }

    /// Returns the `type` of an `OpenAI` error object for this error.
    #[must_use]
    pub fn error_type(&self) -> &str {
        match self {
            Self::UnsupportedRequest { .. } => "invalid_request_error",
            Self::Upstream { error_type, .. } => error_type,
            _ => "provider_error",
        }
    }

    /// Returns this error in the `OpenAI` error format.
    pub(crate) fn body(&self) -> Value {
        json!({"error": {
            "message": self.to_string(),
            "type": self.error_type(),
            "code": self.status(),
        }})
    }
}

pub(crate) fn unsupported_request(model: &RouteableModel, message: String) -> ProviderError {
    ProviderError::UnsupportedRequest {
        provider_id: model.provider.to_string(),
        message,
    }
}

fn unreadable_answer() -> ProviderError {
    ProviderError::Upstream {
        status: 502,
        error_type: "upstream_error".to_string(),
        message: "the upstream sent a success status without a readable answer".to_string(),
    }
}

fn provider_for<'a>(
    registry: &'a ProviderRegistry,
    model: &RouteableModel,
) -> Result<&'a ProviderConfig, ProviderError> {
    registry
        .provider(&model.provider)
        .ok_or_else(|| ProviderError::UnknownProvider {
            provider_id: model.provider.to_string(),
        })
}

/// Reads a whole response. `timeout` limits this only where the request itself
/// has no time limit for the full response.
pub(crate) async fn buffered_provider_response(
    response: reqwest::Response,
    timeout: Option<Duration>,
) -> Result<ProviderResponse, ProviderError> {
    let status = response.status();
    let text = match timeout {
        Some(timeout) => tokio::time::timeout(timeout, response.text())
            .await
            .map_err(|_| timeout_error(timeout))??,
        None => response.text().await?,
    };
    let body = serde_json::from_str(&text);
    let body = if status.is_success() {
        body.map_err(|_| unreadable_answer())?
    } else {
        openai_error_body(status.as_u16(), body.unwrap_or(Value::String(text)))
    };
    Ok(ProviderResponse {
        status: status.as_u16(),
        body,
    })
}

/// Turns a non-success response to a streaming request into one JSON body.
pub(crate) async fn error_stream_response(
    response: reqwest::Response,
    provider: &ProviderConfig,
) -> Result<ProviderStreamResponse, ProviderError> {
    let response = buffered_provider_response(response, provider_timeout(provider)).await?;
    let body = Bytes::from(response.body.to_string());
    Ok(ProviderStreamResponse {
        status: response.status,
        stream: Box::pin(stream::once(async move { Ok(body) })),
    })
}

pub(crate) fn byte_stream(response: reqwest::Response) -> ByteStream {
    response.bytes_stream().map_err(ProviderError::Http).boxed()
}

/// Resolves an API key from the provider configuration.
/// First checks for an environment variable, then falls back to sshenv vault.
fn resolve_api_key_from_provider(
    provider: &ProviderConfig,
    env_var: &str,
) -> Result<String, String> {
    // First try environment variable.
    if let Ok(api_key) = std::env::var(env_var) {
        return Ok(api_key);
    }

    // Fall back to sshenv vault if auth_backend is "sshenv".
    if provider.auth_backend.as_deref().unwrap_or("sshenv") == "sshenv" {
        let profile = provider.auth_profile.as_ref().ok_or_else(|| {
            "provider has sshenv auth_backend but no auth_profile set".to_string()
        })?;
        let vault = provider
            .auth_vault_path
            .as_ref()
            .map_or_else(default_provider_auth_vault_path, |path| {
                expand_tilde_path(path)
            });
        let vault_display = vault.display().to_string();
        let store = sshenv_vault::SshenvStore::new(sshenv_vault::SshenvStoreConfig::new(&vault));
        let values = store
            .get_profile(profile)
            .map_err(|e| format!("failed to read sshenv auth profile {profile}: {e}"))?
            .ok_or_else(|| {
                format!("sshenv auth profile {profile} was not found in {vault_display}")
            })?;

        // Try with BROUTER_ prefix first, then without.
        let prefixed_key = format!("BROUTER_{env_var}");
        if let Some(value) = values.get(&prefixed_key) {
            return Ok(value.to_string());
        }
        if let Some(value) = values.get(env_var) {
            return Ok(value.to_string());
        }

        return Err(format!(
            "sshenv auth profile {profile} does not contain {env_var}"
        ));
    }

    Err(format!(
        "environment variable {env_var} is not set and no sshenv fallback configured"
    ))
}

#[allow(clippy::or_fun_call, clippy::unnecessary_fallible_conversions)]
fn default_provider_auth_vault_path() -> std::path::PathBuf {
    let default = {
        let home = std::env::var("HOME").unwrap_or_default();
        std::path::PathBuf::from(home).join(".local/state/brouter/auth/vault")
    };
    std::env::var("BROUTER_AUTH_VAULT").map_or(default, std::path::PathBuf::from)
}

#[allow(clippy::option_if_let_else)]
fn expand_tilde_path(path: &str) -> std::path::PathBuf {
    if let Some(stripped) = path.strip_prefix("~/") {
        let home = std::env::var("HOME").unwrap_or_default();
        std::path::PathBuf::from(home).join(stripped)
    } else {
        std::path::PathBuf::from(path)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::net::SocketAddr;

    use axum::routing::post;
    use axum::{Json, Router as AxumRouter};
    use brouter_api_models::{ChatMessage, MessageContent, ReasoningEffort};
    use brouter_config_models::{BrouterConfig, ModelConfig, ProviderConfig, ProviderKind};
    use brouter_introspection_models::IntrospectionRequest;
    use brouter_provider_models::{ModelCapability, ModelId, ProviderId};
    use serde_json::{Value, json};

    use super::*;

    #[tokio::test]
    async fn openai_compatible_forwarding_rewrites_model() {
        let upstream = spawn_echo_upstream().await;
        let config = test_config(upstream);
        let registry = ProviderRegistry::from_config(&config);
        let model = RouteableModel {
            id: ModelId::new("auto_selected"),
            provider: ProviderId::new("fake"),
            upstream_model: "real-upstream-model".to_string(),
            context_window: 8_192,
            input_cost_per_million: 0.0,
            output_cost_per_million: 0.0,
            quality: 80,
            capabilities: vec![ModelCapability::Chat],
            attributes: BTreeMap::new(),
            display_badges: Vec::new(),
            max_estimated_cost: None,
            metadata: brouter_catalog_models::ResolvedModelMetadata::default(),
        };

        let response = ProviderClient::new()
            .chat_completions(&registry, &model, &chat_request(false))
            .await
            .expect("provider forwarding should succeed");

        assert_eq!(response.status, 200);
        assert_eq!(response.body["model"], "real-upstream-model");
    }

    #[test]
    fn openai_compatible_request_maps_reasoning_effort() {
        let model = RouteableModel {
            id: ModelId::new("auto_selected"),
            provider: ProviderId::new("fake"),
            upstream_model: "real-upstream-model".to_string(),
            context_window: 8_192,
            input_cost_per_million: 0.0,
            output_cost_per_million: 0.0,
            quality: 80,
            capabilities: vec![ModelCapability::Chat],
            attributes: BTreeMap::new(),
            display_badges: Vec::new(),
            max_estimated_cost: None,
            metadata: brouter_catalog_models::ResolvedModelMetadata::default(),
        };
        let provider = ProviderConfig {
            kind: Some(ProviderKind::OpenAiCompatible),
            preset: None,
            base_url: Some("http://localhost/v1".to_string()),
            api_key_env: None,
            timeout_ms: None,
            max_estimated_cost: None,
            auth_backend: None,
            auth_profile: None,
            auth_vault_path: None,
            introspection: brouter_config_models::ProviderIntrospectionConfig::default(),
            resource_pools: Vec::new(),
            controls: brouter_config_models::ProviderControlsConfig::default(),
            virtual_variants: brouter_config_models::VirtualVariantsConfig::default(),
            attribute_mappings: BTreeMap::new(),
            omit_request_fields: Vec::new(),
        };
        let mut request = chat_request(false);

        request.reasoning_effort = Some(ReasoningEffort::None);
        let body = openai_compatible_request_body(&provider, &model, &request);
        assert!(body.get("reasoning_effort").is_none());

        request.reasoning_effort = Some(ReasoningEffort::Max);
        let body = openai_compatible_request_body(&provider, &model, &request);
        assert_eq!(body["reasoning_effort"], "high");
    }

    #[test]
    fn openai_compatible_request_preserves_assistant_reasoning_content() {
        let model = RouteableModel {
            id: ModelId::new("auto_selected"),
            provider: ProviderId::new("fake"),
            upstream_model: "deepseek-thinker".to_string(),
            context_window: 8_192,
            input_cost_per_million: 0.0,
            output_cost_per_million: 0.0,
            quality: 80,
            capabilities: vec![ModelCapability::Chat, ModelCapability::Reasoning],
            attributes: BTreeMap::new(),
            display_badges: Vec::new(),
            max_estimated_cost: None,
            metadata: brouter_catalog_models::ResolvedModelMetadata::default(),
        };
        let provider = ProviderConfig {
            kind: Some(ProviderKind::OpenAiCompatible),
            preset: None,
            base_url: Some("http://localhost/v1".to_string()),
            api_key_env: None,
            timeout_ms: None,
            max_estimated_cost: None,
            auth_backend: None,
            auth_profile: None,
            auth_vault_path: None,
            introspection: brouter_config_models::ProviderIntrospectionConfig::default(),
            resource_pools: Vec::new(),
            controls: brouter_config_models::ProviderControlsConfig::default(),
            virtual_variants: brouter_config_models::VirtualVariantsConfig::default(),
            attribute_mappings: BTreeMap::new(),
            omit_request_fields: Vec::new(),
        };
        let request: ChatCompletionRequest = serde_json::from_value(json!({
            "model": "brouter/auto",
            "messages": [
                {"role": "user", "content": "hi"},
                {
                    "role": "assistant",
                    "content": "hello",
                    "reasoning_content": "thinking trace"
                },
                {"role": "user", "content": "again"}
            ]
        }))
        .expect("request should deserialize");

        let body = openai_compatible_request_body(&provider, &model, &request);
        assert_eq!(
            body["messages"][1]["reasoning_content"],
            json!("thinking trace"),
            "assistant reasoning_content must round-trip to upstream"
        );
    }

    #[tokio::test]
    async fn openai_compatible_introspection_maps_rich_model_catalog() {
        let upstream = spawn_models_upstream().await;
        let config = test_config(upstream);
        let registry = ProviderRegistry::from_config(&config);
        let snapshot = ProviderClient::new()
            .introspect(
                &registry,
                &ProviderId::new("fake"),
                IntrospectionRequest::default(),
            )
            .await
            .expect("introspection should succeed");

        let model = snapshot
            .catalog
            .expect("catalog should exist")
            .models
            .get("real-upstream-model")
            .expect("model should be mapped")
            .clone();
        assert_eq!(model.fields.context_window.value, Some(128_000));
        assert_eq!(model.fields.input_cost_per_million.value, Some(1.0));
        assert!(
            model
                .fields
                .capabilities
                .value
                .expect("capabilities should exist")
                .contains(&ModelCapability::Tools)
        );
    }

    #[tokio::test]
    async fn openrouter_introspection_maps_account_credits() {
        let upstream = spawn_openrouter_upstream().await;
        let mut config = test_config(upstream);
        let provider = config
            .providers
            .remove("fake")
            .expect("fake provider should exist");
        config.providers.insert("openrouter".to_string(), provider);
        let registry = ProviderRegistry::from_config(&config);
        let snapshot = ProviderClient::new()
            .introspect(
                &registry,
                &ProviderId::new("openrouter"),
                IntrospectionRequest::default(),
            )
            .await
            .expect("introspection should succeed");

        let account = snapshot.account.expect("account should be mapped");
        assert_eq!(account.pools[0].remaining, Some(7.5));
        assert_eq!(account.pools[0].total, Some(10.0));
        assert_eq!(account.pools[0].used, Some(2.5));
    }

    #[tokio::test]
    async fn openai_compatible_streaming_returns_raw_response() {
        let upstream = spawn_echo_upstream().await;
        let config = test_config(upstream);
        let registry = ProviderRegistry::from_config(&config);
        let model = RouteableModel {
            id: ModelId::new("auto_selected"),
            provider: ProviderId::new("fake"),
            upstream_model: "real-streaming-model".to_string(),
            context_window: 8_192,
            input_cost_per_million: 0.0,
            output_cost_per_million: 0.0,
            quality: 80,
            capabilities: vec![ModelCapability::Chat],
            attributes: BTreeMap::new(),
            display_badges: Vec::new(),
            max_estimated_cost: None,
            metadata: brouter_catalog_models::ResolvedModelMetadata::default(),
        };

        let mut response = ProviderClient::new()
            .chat_completions_response(&registry, &model, &chat_request(true))
            .await
            .expect("provider forwarding should succeed");
        let body = response
            .stream
            .next()
            .await
            .expect("stream should yield")
            .expect("body should be readable");
        let body = String::from_utf8(body.to_vec()).expect("body should be utf8");

        assert!(body.contains("real-streaming-model"));
    }

    async fn spawn_openrouter_upstream() -> String {
        async fn models() -> Json<Value> {
            Json(json!({"data": []}))
        }
        async fn auth_key() -> Json<Value> {
            Json(json!({
                "data": {
                    "hash": "key-hash",
                    "usage": 2.5,
                    "limit": 10.0,
                    "limit_remaining": 7.5,
                    "is_free_tier": false
                }
            }))
        }
        let app = AxumRouter::new()
            .route("/v1/models", axum::routing::get(models))
            .route("/v1/auth/key", axum::routing::get(auth_key));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listener should bind");
        let address = listener.local_addr().expect("address should be available");
        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("fake upstream should serve");
        });
        base_url(address)
    }

    async fn spawn_models_upstream() -> String {
        async fn models() -> Json<Value> {
            Json(json!({
                "data": [{
                    "id": "real-upstream-model",
                    "context_length": 128_000,
                    "pricing": {"prompt": "0.000001", "completion": "0.000002"},
                    "supported_parameters": ["tools", "response_format"]
                }]
            }))
        }
        let app = AxumRouter::new().route("/v1/models", axum::routing::get(models));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listener should bind");
        let address = listener.local_addr().expect("address should be available");
        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("fake upstream should serve");
        });
        base_url(address)
    }

    async fn spawn_echo_upstream() -> String {
        async fn echo(Json(body): Json<Value>) -> Json<Value> {
            Json(json!({
                "id": "chatcmpl-test",
                "object": "chat.completion",
                "model": body["model"].clone(),
                "choices": []
            }))
        }

        let app = AxumRouter::new().route("/v1/chat/completions", post(echo));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listener should bind");
        let address = listener.local_addr().expect("address should be available");
        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("fake upstream should serve");
        });
        base_url(address)
    }

    fn base_url(address: SocketAddr) -> String {
        format!("http://{address}/v1")
    }

    fn test_config(base_url: String) -> BrouterConfig {
        let mut providers = BTreeMap::new();
        providers.insert(
            "fake".to_string(),
            ProviderConfig {
                kind: Some(ProviderKind::OpenAiCompatible),
                preset: None,
                base_url: Some(base_url),
                api_key_env: None,
                timeout_ms: None,
                max_estimated_cost: None,
                auth_backend: None,
                auth_profile: None,
                auth_vault_path: None,
                introspection: brouter_config_models::ProviderIntrospectionConfig::default(),
                resource_pools: Vec::new(),
                controls: brouter_config_models::ProviderControlsConfig::default(),
                virtual_variants: brouter_config_models::VirtualVariantsConfig::default(),
                attribute_mappings: BTreeMap::new(),
                omit_request_fields: Vec::new(),
            },
        );
        let mut models = BTreeMap::new();
        models.insert(
            "auto_selected".to_string(),
            ModelConfig {
                provider: "fake".to_string(),
                model: "real-upstream-model".to_string(),
                context_window: Some(8_192),
                input_cost_per_million: None,
                output_cost_per_million: None,
                quality: Some(80),
                capabilities: vec!["chat".to_string()],
                attributes: BTreeMap::new(),
                display_badges: Vec::new(),
                max_estimated_cost: None,
                metadata_overrides: None,
            },
        );
        BrouterConfig {
            providers,
            models,
            ..BrouterConfig::default()
        }
    }

    fn chat_request(stream: bool) -> ChatCompletionRequest {
        ChatCompletionRequest {
            model: "brouter/auto".to_string(),
            messages: vec![ChatMessage {
                role: "user".to_string(),
                content: MessageContent::Text("hello".to_string()),
                name: None,
                tool_calls: None,
                tool_call_id: None,
                extra: BTreeMap::new(),
            }],
            temperature: None,
            top_p: None,
            max_tokens: None,
            reasoning_effort: None,
            stream: Some(stream),
            tools: None,
            tool_choice: None,
            response_format: None,
            metadata: None,
            extra: BTreeMap::new(),
        }
    }

    #[test]
    fn sent_controls_are_those_in_the_provider_request() {
        let provider = |id: &str, config: Value| {
            let config = json!({"providers": {id: config}});
            let config = serde_json::from_value(config).expect("config should be valid");
            ProviderRegistry::from_config(&config)
        };
        let mut model = conversation_tests::model();
        model.provider = ProviderId::new("p");
        model
            .attributes
            .insert("latency_class".to_string(), "standard".to_string());
        let mut request = chat_request(false);
        request.reasoning_effort = Some(ReasoningEffort::Max);
        request
            .extra
            .insert("service_tier".to_string(), json!("priority"));

        let omits = json!({"controls": {
            "omit_request_fields": ["reasoning_effort"],
            "attribute_mappings": {
                "latency_class": {"standard": {"omit_request_fields": ["service_tier"]}},
            },
        }});
        for (id, config, service_tier, reasoning_effort) in [
            ("p", json!({}), Some("priority"), Some("high")),
            ("p", omits, None, None),
            ("p", json!({"kind": "anthropic"}), None, Some("max")),
            (
                "p",
                json!({"kind": "openai-codex"}),
                Some("priority"),
                Some("high"),
            ),
            ("other", json!({}), None, None),
        ] {
            let sent = sent_controls(&provider(id, config.clone()), &model, &request);
            assert_eq!(sent.service_tier.as_deref(), service_tier, "{config}");
            assert_eq!(
                sent.reasoning_effort.as_deref(),
                reasoning_effort,
                "{config}"
            );
        }

        // With this limit Anthropic gets no thinking budget.
        request.max_tokens = Some(100);
        let anthropic = provider("p", json!({"kind": "anthropic"}));
        assert_eq!(
            sent_controls(&anthropic, &model, &request),
            SentControls::default()
        );
        // This request cannot be translated, so nothing is sent.
        request.extra.insert("n".to_string(), json!(2));
        let codex = provider("p", json!({"kind": "openai-codex"}));
        assert_eq!(
            sent_controls(&codex, &model, &request),
            SentControls::default()
        );
    }
}
