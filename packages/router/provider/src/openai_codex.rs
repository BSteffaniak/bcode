use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use brouter_api_models::{ChatCompletionRequest, ChatMessage, ReasoningEffort};
use brouter_catalog_models::{MetadataProvenance, MetadataSource};
use brouter_config_models::{ProviderConfig, ProviderKind};
use brouter_introspection_models::{
    AccountSnapshot, AccountStatus, IntrospectionRequest, IntrospectionSnapshot,
    IntrospectionWarning, ResourceKind, ResourcePool, ResourceScope, ResourceSelector,
    ResourceUnit, SnapshotSource, SnapshotSourceKind,
};
use brouter_provider_models::{ModelCapability, ProviderId, RouteableModel};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::answer::{
    AnswerDecoder, AnswerEvent, FinishReason, UpstreamFailure, collect_answer, openai_stream,
    usage_object,
};
use crate::chat_input::{self, Part, ResponseFormat, ToolChoice};
use crate::{
    ProviderCheck, ProviderError, ProviderResponse, ProviderStreamResponse, RequestTimeoutScope,
    apply_attribute_mappings, buffered_provider_response, byte_stream, default_auth_vault_path,
    error_stream_response, expand_home, public_url, send_provider_request, unsupported_request,
};

const OPENAI_CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const OPENAI_CODEX_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const OPENAI_CODEX_API_ENDPOINT: &str = "https://chatgpt.com/backend-api/codex/responses";
/// Time limit for a token refresh. It does not follow the provider's timeout: a
/// refresh cut short may lose the new refresh token.
const TOKEN_REFRESH_TIMEOUT: Duration = Duration::from_secs(30);
const BROUTER_PREFIX: &str = "BROUTER_OPENAI";

#[derive(Clone)]
pub struct CodexAuth {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: Option<u64>,
    pub account_id: Option<String>,
    pub profile: String,
    pub vault: PathBuf,
}

#[derive(Deserialize)]
struct OpenAiOauthTokenResponse {
    access_token: String,
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
}

/// Prints no field, since they hold the tokens.
impl std::fmt::Debug for OpenAiOauthTokenResponse {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OpenAiOauthTokenResponse")
            .finish_non_exhaustive()
    }
}

pub async fn chat_completions(
    http: &reqwest::Client,
    provider: &ProviderConfig,
    model: &RouteableModel,
    request: &ChatCompletionRequest,
) -> Result<ProviderResponse, ProviderError> {
    let body = request_body(provider, model, request)?;
    let auth = current_auth(http, provider, model).await?;
    let builder = codex_request(http, OPENAI_CODEX_API_ENDPOINT, &body, request, &auth);
    answer(builder, provider, model).await
}

pub async fn chat_completions_response(
    http: &reqwest::Client,
    provider: &ProviderConfig,
    model: &RouteableModel,
    request: &ChatCompletionRequest,
) -> Result<ProviderStreamResponse, ProviderError> {
    let body = request_body(provider, model, request)?;
    let auth = current_auth(http, provider, model).await?;
    let builder = codex_request(http, OPENAI_CODEX_API_ENDPOINT, &body, request, &auth);
    streamed_answer(builder, provider, model).await
}

async fn current_auth(
    http: &reqwest::Client,
    provider: &ProviderConfig,
    model: &RouteableModel,
) -> Result<CodexAuth, ProviderError> {
    let mut auth = codex_auth(provider, model)?;
    refresh_auth_if_needed(http, &mut auth, model).await?;
    Ok(auth)
}

/// Sends a request and collects its event stream into one response.
pub async fn answer(
    builder: reqwest::RequestBuilder,
    provider: &ProviderConfig,
    model: &RouteableModel,
) -> Result<ProviderResponse, ProviderError> {
    let response =
        send_provider_request(builder, provider, RequestTimeoutScope::FullResponse).await?;
    if !response.status().is_success() {
        return buffered_provider_response(response, None).await;
    }
    let status = response.status().as_u16();
    let upstream = byte_stream(response);
    let body = collect_answer(upstream, Decoder::default(), &model.upstream_model).await?;
    Ok(ProviderResponse { status, body })
}

/// Sends a request and converts its event stream while it arrives.
pub async fn streamed_answer(
    builder: reqwest::RequestBuilder,
    provider: &ProviderConfig,
    model: &RouteableModel,
) -> Result<ProviderStreamResponse, ProviderError> {
    let response =
        send_provider_request(builder, provider, RequestTimeoutScope::InitialResponse).await?;
    if !response.status().is_success() {
        return error_stream_response(response, provider).await;
    }
    Ok(ProviderStreamResponse {
        status: response.status().as_u16(),
        stream: openai_stream(
            byte_stream(response),
            Decoder::default(),
            model.upstream_model.clone(),
        ),
    })
}

pub async fn introspect(
    http: &reqwest::Client,
    provider_id: &ProviderId,
    provider: &ProviderConfig,
    request: IntrospectionRequest,
) -> Result<IntrospectionSnapshot, ProviderError> {
    let model = introspection_model(provider_id);
    let auth = current_auth(http, provider, &model).await?;

    let mut warnings = Vec::new();
    let mut account = None;
    if request.include_account || request.include_limits {
        match fetch_usage_snapshot(http, provider_id, provider, &auth).await {
            Some(snapshot) => account = Some(snapshot),
            None => warnings.push(IntrospectionWarning::new(
                "codex_usage_unavailable",
                "OpenAI Codex usage endpoints did not return a recognized usage payload",
            )),
        }
    }

    Ok(IntrospectionSnapshot {
        provider: provider_id.clone(),
        fetched_at_ms: unix_millis(),
        source: SnapshotSource {
            kind: SnapshotSourceKind::ProviderApi,
            endpoint: Some("chatgpt.com/backend-api".to_string()),
            label: Some("openai_codex_usage".to_string()),
        },
        catalog: None,
        account,
        warnings,
    })
}

/// Checks the credentials against the usage endpoints. Those are not documented, so
/// only a refusal of the login counts as a failure, not an answer of another kind.
pub async fn check(
    http: &reqwest::Client,
    provider_id: &ProviderId,
    provider: &ProviderConfig,
) -> Result<ProviderCheck, ProviderError> {
    let auth = current_auth(http, provider, &introspection_model(provider_id)).await?;
    let mut has_answer = false;
    let mut is_refused = false;
    let mut last_error = None;
    for endpoint in codex_usage_endpoints(provider) {
        match codex_usage_request(http, provider, &auth, &endpoint).await {
            Ok(response) if response.status().is_success() => return Ok(ProviderCheck::Confirmed),
            Ok(response) => {
                has_answer = true;
                is_refused |= response.status() == reqwest::StatusCode::UNAUTHORIZED;
            }
            Err(error) => last_error = Some(error),
        }
    }
    if is_refused {
        return Err(ProviderError::Auth {
            provider_id: provider_id.to_string(),
            message: "the ChatGPT/Codex login was refused with 401 Unauthorized".to_string(),
        });
    }
    match last_error {
        Some(error) if !has_answer => Err(error),
        _ => Ok(ProviderCheck::Unconfirmed {
            reason: "no usage endpoint accepted or refused the login",
        }),
    }
}

fn introspection_model(provider_id: &ProviderId) -> RouteableModel {
    RouteableModel {
        id: brouter_provider_models::ModelId::new("openai_codex_introspection"),
        provider: provider_id.clone(),
        upstream_model: "gpt-5.5".to_string(),
        context_window: 1_000_000,
        input_cost_per_million: 0.0,
        output_cost_per_million: 0.0,
        quality: 0,
        capabilities: vec![ModelCapability::Chat],
        attributes: BTreeMap::new(),
        display_badges: Vec::new(),
        max_estimated_cost: None,
        metadata: brouter_catalog_models::ResolvedModelMetadata::default(),
    }
}

async fn fetch_usage_snapshot(
    http: &reqwest::Client,
    provider_id: &ProviderId,
    provider: &ProviderConfig,
    auth: &CodexAuth,
) -> Option<AccountSnapshot> {
    for endpoint in codex_usage_endpoints(provider) {
        let Ok(response) = codex_usage_request(http, provider, auth, &endpoint).await else {
            continue;
        };
        if !response.status().is_success() {
            continue;
        }
        let Ok(value) = response.json::<Value>().await else {
            continue;
        };
        let pools = usage_resource_pools(provider_id, &endpoint, &value);
        if !pools.is_empty() {
            return Some(AccountSnapshot {
                account_id: auth.account_id.clone(),
                status: AccountStatus::Available,
                pools,
            });
        }
    }
    None
}

fn codex_usage_endpoints(provider: &ProviderConfig) -> Vec<String> {
    if !provider.introspection.usage_endpoints.is_empty() {
        let url = |endpoint: &String| {
            if endpoint.starts_with("http://") || endpoint.starts_with("https://") {
                endpoint.clone()
            } else {
                format!("https://chatgpt.com{endpoint}")
            }
        };
        let endpoints = &provider.introspection.usage_endpoints;
        return endpoints.iter().map(url).collect();
    }
    vec![
        "https://chatgpt.com/backend-api/codex/usage".to_string(),
        "https://chatgpt.com/backend-api/codex/usage_limits".to_string(),
        "https://chatgpt.com/backend-api/codex/limits".to_string(),
        "https://chatgpt.com/backend-api/accounts/check/v4".to_string(),
    ]
}

async fn codex_usage_request(
    http: &reqwest::Client,
    provider: &ProviderConfig,
    auth: &CodexAuth,
    endpoint: &str,
) -> Result<reqwest::Response, ProviderError> {
    let mut builder = http
        .get(endpoint)
        .bearer_auth(&auth.access_token)
        .header("OpenAI-Beta", "responses=experimental")
        .header("originator", "brouter")
        .header("User-Agent", "brouter/0.1.0")
        .header("accept", "application/json");
    if let Some(account_id) = &auth.account_id {
        builder = builder.header("ChatGPT-Account-Id", account_id);
    }
    send_provider_request(builder, provider, RequestTimeoutScope::FullResponse).await
}

fn usage_resource_pools(
    provider_id: &ProviderId,
    endpoint: &str,
    value: &Value,
) -> Vec<ResourcePool> {
    let mut pools = Vec::new();
    collect_usage_pools(provider_id, endpoint, value, "usage", &mut pools);
    pools
}

fn collect_usage_pools(
    provider_id: &ProviderId,
    endpoint: &str,
    value: &Value,
    path: &str,
    pools: &mut Vec<ResourcePool>,
) {
    match value {
        Value::Object(object) => {
            if let Some(pool) = resource_pool_from_object(provider_id, endpoint, path, object) {
                pools.push(pool);
            }
            for (key, child) in object {
                collect_usage_pools(
                    provider_id,
                    endpoint,
                    child,
                    &format!("{path}.{key}"),
                    pools,
                );
            }
        }
        Value::Array(values) => {
            for (index, child) in values.iter().enumerate() {
                collect_usage_pools(
                    provider_id,
                    endpoint,
                    child,
                    &format!("{path}[{index}]"),
                    pools,
                );
            }
        }
        _ => {}
    }
}

fn resource_pool_from_object(
    provider_id: &ProviderId,
    endpoint: &str,
    path: &str,
    object: &serde_json::Map<String, Value>,
) -> Option<ResourcePool> {
    let total = number_field(object, &["total", "limit", "quota", "max", "maximum"]);
    let used = number_field(object, &["used", "consumed", "usage", "current"]);
    let remaining = number_field(
        object,
        &["remaining", "available", "left", "remaining_count"],
    )
    .or_else(|| total.zip(used).map(|(total, used)| (total - used).max(0.0)));
    if total.is_none() && used.is_none() && remaining.is_none() {
        return None;
    }

    let label = string_field(object, &["id", "name", "type", "bucket", "window"])
        .unwrap_or_else(|| path.to_string());
    Some(ResourcePool {
        id: sanitize_pool_id(&label),
        scope: resource_scope_for_label(&label),
        kind: resource_kind_for_label(&label),
        unit: resource_unit_for_label(&label),
        remaining,
        total,
        used,
        refill_at_ms: timestamp_ms_field(object, &["refill_at", "refill_at_ms"]),
        reset_at_ms: timestamp_ms_field(object, &["reset_at", "reset_at_ms", "resets_at"]),
        expires_at_ms: timestamp_ms_field(object, &["expires_at", "expires_at_ms"]),
        applies_to: usage_selector(provider_id, &label),
        provenance: MetadataProvenance {
            source: MetadataSource::ProviderApi,
            source_label: Some("openai_codex_usage".to_string()),
            source_url: Some(public_url(endpoint)),
            reason: Some(path.to_string()),
            verified_at_ms: Some(unix_millis()),
        },
    })
}

fn number_field(object: &serde_json::Map<String, Value>, names: &[&str]) -> Option<f64> {
    names
        .iter()
        .find_map(|name| object.get(*name).and_then(value_as_f64))
}

fn string_field(object: &serde_json::Map<String, Value>, names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| {
        object
            .get(*name)
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    })
}

/// Reads a Unix timestamp in seconds or milliseconds. One that is negative or too large
/// is ignored.
fn timestamp_ms_field(object: &serde_json::Map<String, Value>, names: &[&str]) -> Option<u64> {
    let value = number_field(object, names)?;
    let seconds = if value < 10_000_000_000.0 {
        value
    } else {
        value / 1_000.0
    };
    let time = std::time::Duration::try_from_secs_f64(seconds).ok()?;
    u64::try_from(time.as_millis()).ok()
}

fn value_as_f64(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|value| value.parse().ok()))
}

fn sanitize_pool_id(label: &str) -> String {
    let id = label
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect::<String>();
    id.trim_matches('_').to_string()
}

fn resource_scope_for_label(label: &str) -> ResourceScope {
    let label = label.to_lowercase();
    if label.contains("priority") || label.contains("tier") || label.contains("thinking") {
        ResourceScope::Attribute
    } else if label.contains("model") || label.contains("gpt") || label.contains("codex") {
        ResourceScope::Model
    } else {
        ResourceScope::Account
    }
}

fn resource_kind_for_label(label: &str) -> ResourceKind {
    let label = label.to_lowercase();
    if label.contains("priority") {
        ResourceKind::PriorityAllowance
    } else if label.contains("token") {
        ResourceKind::TokenBudget
    } else if label.contains("rate") {
        ResourceKind::RateLimit
    } else if label.contains("request") || label.contains("message") || label.contains("5h") {
        ResourceKind::RequestBudget
    } else {
        ResourceKind::SubscriptionAllowance
    }
}

fn resource_unit_for_label(label: &str) -> ResourceUnit {
    let label = label.to_lowercase();
    if label.contains("token") {
        ResourceUnit::Tokens
    } else if label.contains("rpm") || label.contains("request_per_minute") {
        ResourceUnit::RequestsPerMinute
    } else if label.contains("percent") || label.contains("ratio") {
        ResourceUnit::Percent
    } else {
        ResourceUnit::Requests
    }
}

fn usage_selector(provider_id: &ProviderId, label: &str) -> ResourceSelector {
    let mut attributes = BTreeMap::new();
    let lower = label.to_lowercase();
    if lower.contains("priority") {
        attributes.insert("latency_class".to_string(), "priority".to_string());
    }
    if lower.contains("standard") {
        attributes.insert("latency_class".to_string(), "standard".to_string());
    }
    if lower.contains("high") || lower.contains("reasoning") || lower.contains("thinking") {
        attributes.insert("reasoning_effort".to_string(), "high".to_string());
    }
    ResourceSelector {
        providers: vec![provider_id.clone()],
        upstream_models: Vec::new(),
        configured_models: Vec::new(),
        attributes,
        capabilities: Vec::new(),
    }
}

fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}

fn codex_auth(
    provider: &ProviderConfig,
    model: &RouteableModel,
) -> Result<CodexAuth, ProviderError> {
    if provider.auth_backend.as_deref().unwrap_or("sshenv") != "sshenv" {
        return Err(ProviderError::Auth {
            provider_id: model.provider.to_string(),
            message: "openai-codex providers currently require auth_backend = \"sshenv\""
                .to_string(),
        });
    }
    let profile = provider
        .auth_profile
        .clone()
        .ok_or_else(|| ProviderError::Auth {
            provider_id: model.provider.to_string(),
            message: "openai-codex provider requires auth_profile".to_string(),
        })?;
    let vault = provider
        .auth_vault_path
        .as_ref()
        .map_or_else(default_auth_vault_path, |path| expand_home(path));
    let store = sshenv_vault::SshenvStore::new(sshenv_vault::SshenvStoreConfig::new(vault.clone()));
    let values = store
        .get_profile(&profile)
        .map_err(|error| ProviderError::Auth {
            provider_id: model.provider.to_string(),
            message: format!("failed to read sshenv auth profile {profile}: {error}"),
        })?
        .ok_or_else(|| ProviderError::Auth {
            provider_id: model.provider.to_string(),
            message: format!(
                "sshenv auth profile {profile} was not found in {}",
                vault.display()
            ),
        })?
        .into_iter()
        .map(|(key, value)| (key, value.to_string()))
        .collect::<BTreeMap<_, _>>();

    let access_token = values
        .get(&format!("{BROUTER_PREFIX}_CODEX_ACCESS_TOKEN"))
        .cloned()
        .ok_or_else(|| ProviderError::Auth {
            provider_id: model.provider.to_string(),
            message: format!(
                "sshenv auth profile {profile} does not contain ChatGPT/Codex credentials"
            ),
        })?;
    let refresh_token = values
        .get(&format!("{BROUTER_PREFIX}_CODEX_REFRESH_TOKEN"))
        .cloned();
    let expires_at = values
        .get(&format!("{BROUTER_PREFIX}_CODEX_EXPIRES_AT"))
        .and_then(|value| value.parse().ok());
    let account_id = values
        .get(&format!("{BROUTER_PREFIX}_CODEX_ACCOUNT_ID"))
        .cloned()
        .or_else(|| {
            values
                .get(&format!("{BROUTER_PREFIX}_CODEX_ID_TOKEN"))
                .and_then(|token| chatgpt_account_id_from_access_token(token))
        })
        .or_else(|| chatgpt_account_id_from_access_token(&access_token));

    Ok(CodexAuth {
        access_token,
        refresh_token,
        expires_at,
        account_id,
        profile,
        vault,
    })
}

async fn refresh_auth_if_needed(
    http: &reqwest::Client,
    auth: &mut CodexAuth,
    model: &RouteableModel,
) -> Result<(), ProviderError> {
    let Some(expires_at) = auth.expires_at else {
        return Ok(());
    };
    if expires_at > unix_timestamp().saturating_add(60) {
        return Ok(());
    }
    let refresh_token = auth
        .refresh_token
        .clone()
        .ok_or_else(|| ProviderError::Auth {
            provider_id: model.provider.to_string(),
            message: "ChatGPT/Codex token is expired and no refresh token is available".to_string(),
        })?;
    let refreshed = refresh_openai_codex_token(
        http,
        OPENAI_CODEX_TOKEN_URL,
        TOKEN_REFRESH_TIMEOUT,
        &refresh_token,
        model,
    )
    .await?;
    let next_refresh_token = refreshed.refresh_token.clone().unwrap_or(refresh_token);
    let next_expires_at =
        unix_timestamp().saturating_add(refreshed.expires_in.unwrap_or(3_600).saturating_sub(60));
    let account_id = refreshed
        .id_token
        .as_deref()
        .and_then(chatgpt_account_id_from_access_token)
        .or_else(|| chatgpt_account_id_from_access_token(&refreshed.access_token));
    store_refreshed_auth(
        auth,
        &refreshed,
        &next_refresh_token,
        next_expires_at,
        account_id.as_deref(),
        model,
    )?;
    auth.access_token = refreshed.access_token;
    auth.refresh_token = Some(next_refresh_token);
    auth.expires_at = Some(next_expires_at);
    auth.account_id = account_id;
    Ok(())
}

async fn refresh_openai_codex_token(
    http: &reqwest::Client,
    url: &str,
    timeout: Duration,
    refresh_token: &str,
    model: &RouteableModel,
) -> Result<OpenAiOauthTokenResponse, ProviderError> {
    let params = [
        ("grant_type", "refresh_token"),
        ("client_id", OPENAI_CODEX_CLIENT_ID),
        ("refresh_token", refresh_token),
    ];
    let response = http.post(url).timeout(timeout).form(&params).send().await?;
    let status = response.status();
    // Error bodies may echo submitted credentials. Do not read or expose them.
    if !status.is_success() {
        return Err(ProviderError::Auth {
            provider_id: model.provider.to_string(),
            message: format!("ChatGPT/Codex token refresh failed with {status}"),
        });
    }
    let mut response = response;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len().saturating_add(chunk.len()) > MAX_REFRESH_RESPONSE_BYTES {
            return Err(invalid_refresh_response(model));
        }
        body.extend_from_slice(&chunk);
    }
    decode_refreshed_token(&body, model)
}

const MAX_REFRESH_RESPONSE_BYTES: usize = 64 * 1024;

fn invalid_refresh_response(model: &RouteableModel) -> ProviderError {
    ProviderError::Auth {
        provider_id: model.provider.to_string(),
        message: "invalid ChatGPT/Codex token refresh response".to_string(),
    }
}

fn decode_refreshed_token(
    body: &[u8],
    model: &RouteableModel,
) -> Result<OpenAiOauthTokenResponse, ProviderError> {
    // Serde errors can include unexpected string values from the response, including tokens.
    if body.len() > MAX_REFRESH_RESPONSE_BYTES {
        return Err(invalid_refresh_response(model));
    }
    let token: OpenAiOauthTokenResponse =
        serde_json::from_slice(body).map_err(|_| invalid_refresh_response(model))?;
    if token.access_token.trim().is_empty()
        || token
            .refresh_token
            .as_ref()
            .is_some_and(|value| value.trim().is_empty())
        || token.expires_in == Some(0)
    {
        return Err(ProviderError::Auth {
            provider_id: model.provider.to_string(),
            message: "invalid ChatGPT/Codex token refresh response".to_string(),
        });
    }
    Ok(token)
}

fn store_refreshed_auth(
    auth: &CodexAuth,
    refreshed: &OpenAiOauthTokenResponse,
    next_refresh_token: &str,
    next_expires_at: u64,
    account_id: Option<&str>,
    model: &RouteableModel,
) -> Result<(), ProviderError> {
    let store =
        sshenv_vault::SshenvStore::new(sshenv_vault::SshenvStoreConfig::new(auth.vault.clone()));
    let (mut vault, data_key) =
        store
            .load_and_unlock_profile(&auth.profile)
            .map_err(|_| ProviderError::Auth {
                provider_id: model.provider.to_string(),
                message: "failed to unlock ChatGPT/Codex credential storage".to_string(),
            })?;
    let values = vault
        .profiles
        .profiles
        .get_mut(&auth.profile)
        .ok_or_else(|| ProviderError::Auth {
            provider_id: model.provider.to_string(),
            message: "ChatGPT/Codex credential profile disappeared during refresh".to_string(),
        })?;
    update_refreshed_values(
        values,
        auth,
        refreshed,
        next_refresh_token,
        next_expires_at,
        account_id,
        model,
    )?;
    // One encrypted snapshot preserves profile policies and unrelated credentials. The vault
    // rejects a stale snapshot if another writer commits between unlock and save.
    vault
        .save(&auth.vault, &data_key)
        .map_err(|_| ProviderError::Auth {
            provider_id: model.provider.to_string(),
            message: "failed to persist rotated ChatGPT/Codex credentials; recovery required"
                .to_string(),
        })
}

fn update_refreshed_values(
    values: &mut BTreeMap<String, String>,
    auth: &CodexAuth,
    refreshed: &OpenAiOauthTokenResponse,
    next_refresh_token: &str,
    next_expires_at: u64,
    account_id: Option<&str>,
    model: &RouteableModel,
) -> Result<(), ProviderError> {
    let key = |name: &str| format!("{BROUTER_PREFIX}_CODEX_{name}");
    // Do not overwrite credentials re-enrolled or rotated since this request read them.
    // This detects stale results, but does not serialize remote refresh requests.
    if values.get(&key("ACCESS_TOKEN")) != Some(&auth.access_token)
        || values.get(&key("REFRESH_TOKEN")) != auth.refresh_token.as_ref()
    {
        return Err(ProviderError::Auth {
            provider_id: model.provider.to_string(),
            message: "ChatGPT/Codex credentials changed during refresh; recovery required"
                .to_string(),
        });
    }
    values.insert(key("ACCESS_TOKEN"), refreshed.access_token.clone());
    values.insert(key("REFRESH_TOKEN"), next_refresh_token.to_string());
    values.insert(key("EXPIRES_AT"), next_expires_at.to_string());
    if let Some(id_token) = &refreshed.id_token {
        values.insert(key("ID_TOKEN"), id_token.clone());
    }
    if let Some(account_id) = account_id {
        values.insert(key("ACCOUNT_ID"), account_id.to_string());
    } else {
        values.remove(&key("ACCOUNT_ID"));
    }
    Ok(())
}

/// Builds the Responses API request body, or says what cannot be translated.
pub fn request_body(
    provider: &ProviderConfig,
    model: &RouteableModel,
    request: &ChatCompletionRequest,
) -> Result<Value, ProviderError> {
    let request = chat_input::without_omitted_fields(provider, request);
    let mut body = responses_request_body(model, &request, provider.kind())
        .map_err(|message| unsupported_request(model, message))?;
    apply_attribute_mappings(provider, model, &mut body);
    if provider.kind() == ProviderKind::OpenAiCompatible
        && body["service_tier"] == "standard"
        && crate::is_openai_api(provider)
    {
        body["service_tier"] = json!("default");
    }
    Ok(body)
}

pub fn codex_request(
    http: &reqwest::Client,
    url: &str,
    body: &Value,
    request: &ChatCompletionRequest,
    auth: &CodexAuth,
) -> reqwest::RequestBuilder {
    let mut builder = http
        .post(url)
        .bearer_auth(&auth.access_token)
        .header("OpenAI-Beta", "responses=experimental")
        .header("originator", "brouter")
        .header("User-Agent", "brouter/0.1.0")
        .header("accept", "text/event-stream")
        .json(body);
    if let Some(account_id) = &auth.account_id {
        builder = builder.header("ChatGPT-Account-Id", account_id);
    }
    if let Some(session_id) = codex_session_id(request) {
        builder = builder.header("session_id", session_id);
    }
    builder
}

#[derive(Debug, Serialize)]
struct ResponsesRequest {
    model: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    instructions: String,
    input: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u32>,
    stream: bool,
    store: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<Value>,
    tool_choice: Value,
    parallel_tool_calls: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<ResponsesTextOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<ResponsesReasoningOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    service_tier: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    include: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f64>,
}

#[derive(Debug, Serialize)]
struct ResponsesTextOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    verbosity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    format: Option<Value>,
}

#[derive(Debug, Serialize)]
struct ResponsesReasoningOptions {
    effort: String,
}

/// Models, by provider and upstream name, whose dropped output limit was logged.
static LIMIT_WARNINGS: Mutex<BTreeSet<(String, String)>> = Mutex::new(BTreeSet::new());

/// Notes an output limit and returns whether it is the first one for the model.
fn is_first_limit(warnings: &Mutex<BTreeSet<(String, String)>>, model: &RouteableModel) -> bool {
    warnings
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert((model.provider.to_string(), model.upstream_model.clone()))
}

fn responses_request_body(
    model: &RouteableModel,
    request: &ChatCompletionRequest,
    kind: ProviderKind,
) -> Result<Value, String> {
    chat_input::reject_untranslatable_options(request)?;
    let limit = chat_input::output_limit(request)?;
    let codex = kind == ProviderKind::OpenaiCodex;
    if codex && limit.is_some() && is_first_limit(&LIMIT_WARNINGS, model) {
        tracing::warn!(
            provider_id = %model.provider,
            upstream_model = %model.upstream_model,
            "the ChatGPT/Codex backend accepts no output limit; leaving out `max_tokens` and \
             `max_completion_tokens` in all requests to this model"
        );
    }
    if !chat_input::stop_sequences(request)?.is_empty() {
        return Err("the Responses API accepts no `stop` sequences".to_string());
    }
    let mut input = Vec::new();
    for message in &request.messages {
        input.extend(message_to_responses_input(message)?);
    }
    let instructions = chat_input::instructions(request)?;
    let verbosity = request
        .extra
        .get("verbosity")
        .and_then(Value::as_str)
        .or_else(|| codex.then_some("low"))
        .map(ToOwned::to_owned);
    let format = chat_input::response_format(request)?.map(text_format);
    let body = ResponsesRequest {
        model: model.upstream_model.clone(),
        instructions: if codex && instructions.is_empty() {
            "You are a helpful assistant.".to_string()
        } else {
            instructions
                .iter()
                .map(|parts| joined_text(parts))
                .collect::<Vec<_>>()
                .join("\n\n")
        },
        input,
        max_output_tokens: if codex { None } else { limit },
        stream: true,
        store: false,
        tools: responses_tools(request, codex)?,
        tool_choice: match chat_input::tool_choice(request)? {
            None | Some(ToolChoice::Auto) => json!("auto"),
            Some(ToolChoice::None) => json!("none"),
            Some(ToolChoice::Required) => json!("required"),
            Some(ToolChoice::Function(name)) => json!({"type": "function", "name": name}),
        },
        parallel_tool_calls: chat_input::parallel_tool_calls(request)?.unwrap_or(true),
        text: (verbosity.is_some() || format.is_some())
            .then_some(ResponsesTextOptions { verbosity, format }),
        reasoning: responses_reasoning(request),
        service_tier: request
            .extra
            .get("service_tier")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        include: if codex {
            vec!["reasoning.encrypted_content"]
        } else {
            Vec::new()
        },
        prompt_cache_key: codex_session_id(request),
        temperature: request.temperature,
        top_p: request.top_p,
    };
    serde_json::to_value(body).map_err(|error| error.to_string())
}

/// The Responses API has the fields of `json_schema` beside the type.
fn text_format(format: ResponseFormat<'_>) -> Value {
    match format {
        ResponseFormat::JsonObject => json!({"type": "json_object"}),
        ResponseFormat::JsonSchema(schema) => {
            let mut format = schema.clone();
            format["type"] = json!("json_schema");
            format
        }
    }
}

fn responses_reasoning(request: &ChatCompletionRequest) -> Option<ResponsesReasoningOptions> {
    let effort = match request.reasoning_effort? {
        ReasoningEffort::None => return None,
        ReasoningEffort::Minimal | ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        ReasoningEffort::High | ReasoningEffort::Max => "high",
    };
    Some(ResponsesReasoningOptions {
        effort: effort.to_string(),
    })
}

fn codex_session_id(request: &ChatCompletionRequest) -> Option<String> {
    request
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get("session_id"))
        .and_then(Value::as_str)
        .or_else(|| request.extra.get("session_id").and_then(Value::as_str))
        .filter(|session_id| !session_id.trim().is_empty())
        .map(ToOwned::to_owned)
}

fn message_to_responses_input(message: &ChatMessage) -> Result<Vec<Value>, String> {
    if chat_input::is_instruction(message) {
        return Ok(Vec::new());
    }
    match message.role.as_str() {
        "user" => {
            let content = input_content(&chat_input::content_parts(&message.content)?)?;
            Ok(responses_message("user", &content))
        }
        "assistant" => assistant_items(message),
        "tool" => {
            let parts = chat_input::content_parts(&message.content)?;
            let has_only_text = parts.iter().all(|part| matches!(part, Part::Text { .. }));
            let output = if has_only_text {
                Value::String(message.content.as_text())
            } else {
                Value::Array(input_content(&parts)?)
            };
            Ok(vec![json!({
                "type": "function_call_output",
                "call_id": chat_input::tool_result_id(message)?,
                "output": output,
            })])
        }
        role => Err(chat_input::unsupported_role(role)),
    }
}

fn responses_message(role: &str, content: &[Value]) -> Vec<Value> {
    if content.is_empty() {
        return Vec::new();
    }
    vec![json!({"type": "message", "role": role, "content": content})]
}

fn joined_text(parts: &[Part<'_>]) -> String {
    parts
        .iter()
        .filter_map(|part| match part {
            Part::Text { text, .. } => Some(*text),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn input_content(parts: &[Part<'_>]) -> Result<Vec<Value>, String> {
    parts
        .iter()
        .map(|part| match part {
            Part::Text { text, .. } => Ok(json!({"type": "input_text", "text": text})),
            Part::Image { url, detail, .. } => {
                let mut image = json!({"type": "input_image", "image_url": url});
                if let Some(detail) = detail {
                    image["detail"] = json!(detail);
                }
                Ok(image)
            }
            Part::AnthropicBlock(_) => Err(
                "it does not support content parts in Anthropic's format; use `image_url`"
                    .to_string(),
            ),
        })
        .collect()
}

fn assistant_items(message: &ChatMessage) -> Result<Vec<Value>, String> {
    let content = chat_input::assistant_parts(message)?
        .iter()
        .filter_map(|part| match part {
            Part::Text { text, .. } => Some(json!({"type": "output_text", "text": text})),
            Part::Image { .. } | Part::AnthropicBlock(_) => None,
        })
        .collect::<Vec<_>>();
    let mut items = responses_message("assistant", &content);
    for call in chat_input::tool_calls(message)? {
        items.push(json!({
            "type": "function_call",
            "call_id": call.id,
            "name": call.name,
            "arguments": call.arguments,
        }));
    }
    Ok(items)
}

fn responses_tools(request: &ChatCompletionRequest, codex: bool) -> Result<Vec<Value>, String> {
    Ok(chat_input::tools(request)?
        .into_iter()
        .map(|tool| {
            let mut body = json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description.unwrap_or_default(),
                "parameters": tool
                    .parameters
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object", "properties": {}})),
            });
            // Responses otherwise normalizes omitted strictness to a strict
            // schema, making optional Chat Completions parameters required.
            if let Some(strict) = tool.strict.or_else(|| (!codex).then_some(false)) {
                body["strict"] = json!(strict);
            }
            body
        })
        .collect())
}

/// Function call seen in a Responses API stream.
#[derive(Debug)]
struct SeenToolCall {
    index: usize,
    has_arguments: bool,
}

/// Decodes the events of a streamed Responses API answer.
#[derive(Debug, Default)]
pub struct Decoder {
    /// Function calls by the upstream index of their output item.
    calls: BTreeMap<u64, SeenToolCall>,
    /// Upstream indexes of the messages whose content already arrived.
    messages: BTreeSet<u64>,
    /// Usage of the response object that ended the answer.
    usage: Option<Value>,
}

impl Decoder {
    /// Opens a function call when its item is first seen. Its arguments may
    /// come in deltas, or only with the finished item.
    fn function_call(&mut self, item_index: u64, item: &Value) -> Vec<AnswerEvent> {
        let mut events = Vec::new();
        if !self.calls.contains_key(&item_index) {
            let index = self.calls.len();
            self.calls.insert(
                item_index,
                SeenToolCall {
                    index,
                    has_arguments: false,
                },
            );
            events.push(AnswerEvent::ToolCall {
                id: string_field_or_empty(item, "call_id"),
                name: string_field_or_empty(item, "name"),
            });
        }
        events
    }

    fn whole_arguments(&mut self, item_index: u64, arguments: &str) -> Vec<AnswerEvent> {
        match self.calls.get(&item_index) {
            Some(call) if !call.has_arguments => self.arguments(item_index, arguments),
            _ => Vec::new(),
        }
    }

    fn arguments(&mut self, item_index: u64, arguments: &str) -> Vec<AnswerEvent> {
        match self.calls.get_mut(&item_index) {
            Some(call) if !arguments.is_empty() => {
                call.has_arguments = true;
                vec![AnswerEvent::ToolArguments {
                    index: call.index,
                    text: arguments.to_string(),
                }]
            }
            _ => Vec::new(),
        }
    }

    fn output_item(&mut self, item_index: u64, item: &Value, done: bool) -> Vec<AnswerEvent> {
        match item.get("type").and_then(Value::as_str) {
            Some("function_call") => {
                let mut events = self.function_call(item_index, item);
                if done {
                    let arguments = string_field_or_empty(item, "arguments");
                    events.extend(self.whole_arguments(item_index, &arguments));
                }
                events
            }
            Some("message") if done && self.messages.insert(item_index) => item
                .get("content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|part| match part.get("type").and_then(Value::as_str) {
                    Some("output_text") => {
                        Some(AnswerEvent::Text(string_field_or_empty(part, "text")))
                    }
                    Some("refusal") => {
                        Some(AnswerEvent::Refusal(string_field_or_empty(part, "refusal")))
                    }
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Ends the answer. The response object says best how, if it has a status.
    fn end(&mut self, event_type: &str, event: &Value) -> AnswerEvent {
        let response = event.get("response");
        let field = |name: &str| response.and_then(|response| response.get(name));
        let status = field("status")
            .and_then(Value::as_str)
            .unwrap_or(match event_type {
                "response.incomplete" => "incomplete",
                "response.failed" => "failed",
                "response.cancelled" => "cancelled",
                _ => "completed",
            });
        self.usage = field("usage").and_then(usage);
        let reason = match status {
            "completed" if self.calls.is_empty() => FinishReason::Stop,
            "completed" => FinishReason::ToolCalls,
            "incomplete" => match field("incomplete_details")
                .and_then(|details| details.get("reason"))
                .and_then(Value::as_str)
            {
                Some("content_filter") => FinishReason::ContentFilter,
                _ => FinishReason::Length,
            },
            _ => {
                return AnswerEvent::Failed(UpstreamFailure::from_error(field("error")));
            }
        };
        AnswerEvent::Finished {
            reason,
            usage: self.usage.clone(),
        }
    }
}

fn usage(usage: &Value) -> Option<Value> {
    let count = |value: &Value, name: &str| value.get(name).and_then(Value::as_u64);
    let detail =
        |details: &str, name: &str| usage.get(details).and_then(|details| count(details, name));
    Some(usage_object(
        count(usage, "input_tokens")?,
        count(usage, "output_tokens")?,
        detail("input_tokens_details", "cached_tokens"),
        detail("output_tokens_details", "reasoning_tokens"),
    ))
}

fn string_field_or_empty(value: &Value, name: &str) -> String {
    value
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

impl AnswerDecoder for Decoder {
    fn usage(&self) -> Option<Value> {
        self.usage.clone()
    }

    fn decode(&mut self, data: &str) -> Vec<AnswerEvent> {
        if data == "[DONE]" {
            return Vec::new();
        }
        let Ok(event) = serde_json::from_str::<Value>(data) else {
            return vec![AnswerEvent::Failed(UpstreamFailure::unreadable_event())];
        };
        let item_index = event
            .get("output_index")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        let event_type = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match event_type {
            "response.created" => event
                .get("response")
                .and_then(|response| response.get("id"))
                .and_then(Value::as_str)
                .map(|id| AnswerEvent::Started { id: id.to_string() })
                .into_iter()
                .collect(),
            "response.output_text.delta" => {
                self.messages.insert(item_index);
                vec![AnswerEvent::Text(string_field_or_empty(&event, "delta"))]
            }
            "response.refusal.delta" => {
                self.messages.insert(item_index);
                vec![AnswerEvent::Refusal(string_field_or_empty(&event, "delta"))]
            }
            "response.output_item.added" | "response.output_item.done" => {
                let done = event_type == "response.output_item.done";
                event
                    .get("item")
                    .map_or_else(Vec::new, |item| self.output_item(item_index, item, done))
            }
            "response.function_call_arguments.delta" => {
                self.arguments(item_index, &string_field_or_empty(&event, "delta"))
            }
            "response.function_call_arguments.done" => {
                self.whole_arguments(item_index, &string_field_or_empty(&event, "arguments"))
            }
            "response.completed"
            | "response.done"
            | "response.incomplete"
            | "response.failed"
            | "response.cancelled" => vec![self.end(event_type, &event)],
            // The fields of an `error` event are its own or in an `error` object.
            "error" => vec![AnswerEvent::Failed(UpstreamFailure::from_error(
                event
                    .get("error")
                    .filter(|error| error.is_object())
                    .or(Some(&event)),
            ))],
            _ => Vec::new(),
        }
    }
}

fn chatgpt_account_id_from_access_token(token: &str) -> Option<String> {
    let payload = token.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
    let claims = serde_json::from_slice::<Value>(&bytes).ok()?;
    claims
        .get("chatgpt_account_id")
        .or_else(|| {
            claims
                .get("https://api.openai.com/auth")
                .and_then(|auth| auth.get("chatgpt_account_id"))
        })
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
}

fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

#[cfg(test)]
mod tests {
    use brouter_api_models::{ChatMessage, MessageContent};
    use brouter_provider_models::{ModelCapability, ModelId, ProviderId};

    use super::*;

    #[test]
    fn refresh_response_rejects_invalid_credentials_without_exposing_values() {
        let model = routeable_model();
        for body in [
            br#"{"access_token":"secret-canary","expires_in":"secret-canary"}"#.as_slice(),
            br#"{"access_token":"secret-canary","refresh_token":false}"#.as_slice(),
            br#"{"access_token":" "}"#.as_slice(),
            br#"{"access_token":"secret-canary","refresh_token":""}"#.as_slice(),
            br#"{"access_token":"secret-canary","expires_in":0}"#.as_slice(),
            b"not-json-secret-canary".as_slice(),
        ] {
            let error = decode_refreshed_token(body, &model).unwrap_err();
            assert!(matches!(error, ProviderError::Auth { .. }));
            assert!(!error.to_string().contains("secret-canary"));
            assert!(!format!("{error:?}").contains("secret-canary"));
        }
    }

    #[test]
    fn rotated_values_preserve_unrelated_secrets_and_reject_stale_results() {
        let auth = CodexAuth {
            access_token: "old-access".to_string(),
            refresh_token: Some("old-refresh".to_string()),
            expires_at: Some(1),
            account_id: None,
            profile: "test".to_string(),
            vault: PathBuf::new(),
        };
        let refreshed = OpenAiOauthTokenResponse {
            access_token: "new-access".to_string(),
            refresh_token: Some("new-refresh".to_string()),
            id_token: None,
            expires_in: Some(3600),
        };
        let mut values = BTreeMap::from([
            (
                "BROUTER_OPENAI_CODEX_ACCESS_TOKEN".to_string(),
                "old-access".to_string(),
            ),
            (
                "BROUTER_OPENAI_CODEX_REFRESH_TOKEN".to_string(),
                "old-refresh".to_string(),
            ),
            (
                "BROUTER_OPENAI_CODEX_ACCOUNT_ID".to_string(),
                "stale-account".to_string(),
            ),
            ("UNRELATED".to_string(), "preserved".to_string()),
        ]);
        update_refreshed_values(
            &mut values,
            &auth,
            &refreshed,
            "new-refresh",
            3601,
            None,
            &routeable_model(),
        )
        .unwrap();
        assert_eq!(values["BROUTER_OPENAI_CODEX_ACCESS_TOKEN"], "new-access");
        assert_eq!(values["BROUTER_OPENAI_CODEX_REFRESH_TOKEN"], "new-refresh");
        assert_eq!(values["BROUTER_OPENAI_CODEX_EXPIRES_AT"], "3601");
        assert!(!values.contains_key("BROUTER_OPENAI_CODEX_ACCOUNT_ID"));
        assert_eq!(values["UNRELATED"], "preserved");
        let before = values.clone();
        let error = update_refreshed_values(
            &mut values,
            &auth,
            &refreshed,
            "stale",
            42,
            Some("wrong"),
            &routeable_model(),
        )
        .unwrap_err();
        assert_eq!(values, before);
        assert!(!error.to_string().contains("new-refresh"));
    }

    #[test]
    fn refresh_response_size_is_bounded() {
        let model = routeable_model();
        let mut body = br#"{"access_token":"access"}"#.to_vec();
        body.resize(MAX_REFRESH_RESPONSE_BYTES, b' ');
        assert!(decode_refreshed_token(&body, &model).is_ok());
        body.push(b' ');
        assert!(decode_refreshed_token(&body, &model).is_err());
    }

    #[test]
    fn refresh_response_accepts_optional_rotation_metadata() {
        let model = routeable_model();
        let token = decode_refreshed_token(br#"{"access_token":"access"}"#, &model).unwrap();
        assert_eq!(token.access_token, "access");
        assert!(token.refresh_token.is_none());
        assert!(token.expires_in.is_none());

        let token = decode_refreshed_token(
            br#"{"access_token":"access","refresh_token":"next","expires_in":3600}"#,
            &model,
        )
        .unwrap();
        assert_eq!(token.refresh_token.as_deref(), Some("next"));
        assert_eq!(token.expires_in, Some(3600));
    }

    #[test]
    fn codex_request_uses_responses_shape() {
        let model = routeable_model();
        let request = ChatCompletionRequest {
            model: "auto".to_string(),
            messages: vec![
                ChatMessage {
                    role: "system".to_string(),
                    content: MessageContent::Text("be helpful".to_string()),
                    name: None,
                    tool_calls: None,
                    tool_call_id: None,
                    extra: BTreeMap::new(),
                },
                ChatMessage {
                    role: "user".to_string(),
                    content: MessageContent::Text("hello".to_string()),
                    name: None,
                    tool_calls: None,
                    tool_call_id: None,
                    extra: BTreeMap::new(),
                },
            ],
            temperature: None,
            top_p: None,
            max_tokens: None,
            reasoning_effort: None,
            stream: Some(true),
            tools: None,
            tool_choice: None,
            response_format: None,
            metadata: None,
            extra: BTreeMap::new(),
        };

        let body = responses_request_body(&model, &request, ProviderKind::OpenaiCodex).unwrap();

        assert_eq!(body["model"], "gpt-5.5");
        assert_eq!(body["instructions"], "be helpful");
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(body["text"]["verbosity"], "low");
        assert_eq!(body["input"][0]["role"], "user");
        assert_eq!(body["input"][0]["content"][0]["type"], "input_text");
    }

    #[test]
    fn a_timestamp_that_makes_no_sense_is_ignored() {
        for (value, expected) in [
            (json!(1_800_000_000), Some(1_800_000_000_000)),
            (json!("1800000000"), Some(1_800_000_000_000)),
            (json!(1_800_000_000_000_u64), Some(1_800_000_000_000)),
            (json!(-1), None),
            (json!(1e22), None),
            (json!(1e300), None),
            (json!("inf"), None),
            (json!("NaN"), None),
        ] {
            let object = json!({"reset_at": value});
            let object = object.as_object().expect("this is an object");
            assert_eq!(
                timestamp_ms_field(object, &["reset_at"]),
                expected,
                "{value}"
            );
        }
    }

    #[test]
    fn codex_request_maps_reasoning_and_service_tier() {
        let model = routeable_model();
        let mut request = test_request();
        request.reasoning_effort = Some(ReasoningEffort::High);
        request.extra.insert(
            "service_tier".to_string(),
            Value::String("priority".to_string()),
        );

        let body = responses_request_body(&model, &request, ProviderKind::OpenaiCodex).unwrap();

        assert_eq!(body["reasoning"]["effort"], "high");
        assert_eq!(body["service_tier"], "priority");
    }

    #[test]
    fn codex_usage_parser_builds_priority_pool() {
        let provider_id = ProviderId::new("openai_max");
        let value = json!({
            "usage_limits": {
                "priority": {
                    "used": 8,
                    "total": 10,
                    "reset_at_ms": 12345
                }
            }
        });

        let endpoint = "https://user:hunter2@example.test/usage?token=hunter2";
        let pools = usage_resource_pools(&provider_id, endpoint, &value);

        assert_eq!(pools.len(), 1);
        assert_eq!(pools[0].kind, ResourceKind::PriorityAllowance);
        assert_eq!(pools[0].remaining, Some(2.0));
        let source_url = pools[0].provenance.source_url.as_deref();
        assert_eq!(source_url, Some("https://example.test/usage"));
        assert_eq!(
            pools[0].applies_to.attributes.get("latency_class"),
            Some(&"priority".to_string())
        );
    }

    #[test]
    fn a_dropped_output_limit_is_logged_once_per_model() {
        let warnings = Mutex::new(BTreeSet::new());
        let model = routeable_model();
        let mut other = routeable_model();
        other.upstream_model = "other".to_string();
        assert!(is_first_limit(&warnings, &model));
        assert!(!is_first_limit(&warnings, &model));
        assert!(is_first_limit(&warnings, &other));
    }

    #[tokio::test]
    async fn token_refresh_has_a_time_limit() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/token", listener.local_addr().unwrap());
        let error = refresh_openai_codex_token(
            &reqwest::Client::new(),
            &url,
            Duration::from_millis(100),
            "refresh",
            &routeable_model(),
        )
        .await
        .unwrap_err();
        assert_eq!(error.status(), 504);
    }

    fn test_request() -> ChatCompletionRequest {
        ChatCompletionRequest {
            model: "auto".to_string(),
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
            stream: Some(true),
            tools: None,
            tool_choice: None,
            response_format: None,
            metadata: None,
            extra: BTreeMap::new(),
        }
    }

    fn routeable_model() -> RouteableModel {
        RouteableModel {
            id: ModelId::new("codex"),
            provider: ProviderId::new("openai_max"),
            upstream_model: "gpt-5.5".to_string(),
            context_window: 1_000_000,
            input_cost_per_million: 0.0,
            output_cost_per_million: 0.0,
            quality: 95,
            capabilities: vec![ModelCapability::Chat],
            attributes: std::collections::BTreeMap::new(),
            display_badges: Vec::new(),
            max_estimated_cost: None,
            metadata: brouter_catalog_models::ResolvedModelMetadata::default(),
        }
    }
}
