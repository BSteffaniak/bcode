//! Remote catalog overlay support for models.bmux.dev.

use crate::{Error, Result, merge_live_snapshots, stamp_missing_pricing_revisions};
use bcode_model_catalog_models::{
    CatalogCapabilities, CatalogDocument, CatalogReasoning, CatalogSourceMetadata,
    LiveCatalogSnapshot, LiveModelMetadata, ModelCatalogEntry, ModelDeployment, ProviderCatalog,
    ProviderErrorHandlingMetadata,
};
use reqwest::{StatusCode, header};
use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

/// Default remote catalog API root.
pub const DEFAULT_REMOTE_CATALOG_URL: &str = "https://models.bmux.dev";

const DISABLE_REMOTE_ENV: &str = "BCODE_DISABLE_REMOTE_MODEL_CATALOG";
const REMOTE_URL_ENV: &str = "BCODE_MODEL_CATALOG_URL";
const CACHE_DIR_ENV: &str = "BCODE_MODEL_CATALOG_CACHE_DIR";
const DEFAULT_TIMEOUT_SECONDS: u64 = 3;
const DEFAULT_FRESH_SECONDS: u64 = 900;
const DEFAULT_MAX_STALE_SECONDS: u64 = 21_600;
const MAX_CACHED_JSON_BYTES: u64 = 16 * 1024 * 1024;

/// Runtime remote catalog overlay configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteCatalogOptions {
    /// Base URL for the remote catalog API: HTTP(S) without credentials, query or fragment.
    ///
    /// The catalog is read from this URL itself if it ends in `/v1/catalog.json`, and from
    /// `/api/v1/catalog` below any other non-default URL.
    pub base_url: String,
    /// Filesystem cache directory.
    pub cache_dir: PathBuf,
    /// HTTP request timeout.
    pub timeout: Duration,
    /// Cache age considered fresh.
    pub fresh_for: Duration,
    /// Maximum age at which cached data is still used, including offline reads.
    pub max_stale: Duration,
    /// Whether remote overlays are disabled.
    pub disabled: bool,
}

impl RemoteCatalogOptions {
    /// Disable remote overlays without reading environment variables or resolving cache paths.
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            base_url: DEFAULT_REMOTE_CATALOG_URL.to_owned(),
            cache_dir: PathBuf::new(),
            timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECONDS),
            fresh_for: Duration::from_secs(DEFAULT_FRESH_SECONDS),
            max_stale: Duration::from_secs(DEFAULT_MAX_STALE_SECONDS),
            disabled: true,
        }
    }

    /// Build options from environment variables and platform defaults.
    ///
    /// Reads `BCODE_MODEL_CATALOG_URL`, `BCODE_MODEL_CATALOG_CACHE_DIR` and
    /// `BCODE_DISABLE_REMOTE_MODEL_CATALOG`. The last disables remote overlays only when it is
    /// `1`, `true`, `TRUE`, `yes` or `YES`.
    #[must_use]
    pub fn from_env() -> Self {
        Self {
            base_url: std::env::var(REMOTE_URL_ENV)
                .ok()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_REMOTE_CATALOG_URL.to_string()),
            cache_dir: std::env::var(CACHE_DIR_ENV)
                .map_or_else(|_| default_cache_dir(), PathBuf::from),
            timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECONDS),
            fresh_for: Duration::from_secs(DEFAULT_FRESH_SECONDS),
            max_stale: Duration::from_secs(DEFAULT_MAX_STALE_SECONDS),
            disabled: std::env::var(DISABLE_REMOTE_ENV)
                .is_ok_and(|value| matches!(value.as_str(), "1" | "true" | "TRUE" | "yes" | "YES")),
        }
    }
}

impl Default for RemoteCatalogOptions {
    fn default() -> Self {
        Self::from_env()
    }
}

/// State of a remote catalog cache entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogCacheState {
    /// Remote overlays are disabled, so the cache was not inspected.
    Disabled,
    /// No cache file age could be read.
    Missing,
    /// Usable, and within both `fresh_for` and `max_stale`.
    Fresh,
    /// Usable, older than `fresh_for` but within `max_stale`.
    Stale,
    /// Older than `max_stale`; the content is not read.
    Expired,
    /// Within `max_stale`, but unreadable, invalid or fetched from another endpoint.
    Corrupt,
}

/// Inspected cached value and its state.
#[derive(Debug)]
pub struct CachedValue<T> {
    /// Cached data, present only in the `Fresh` and `Stale` states.
    pub value: Option<T>,
    /// Usability of the cache entry.
    pub state: CatalogCacheState,
    /// Time since the cache file was modified; absent when `Disabled` or `Missing`.
    pub age: Option<Duration>,
    /// Location of the cache file, whether or not it exists.
    pub path: PathBuf,
}

/// Fetch/cache client for the remote model catalog API.
#[derive(Debug, Clone)]
pub struct RemoteCatalogClient {
    options: RemoteCatalogOptions,
    http: reqwest::Client,
}

impl RemoteCatalogClient {
    /// Create a remote catalog client.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP client cannot be constructed.
    pub fn new(options: RemoteCatalogOptions) -> Result<Self> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(options.timeout)
            .user_agent(concat!("bcode/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|error| Error::RemoteCatalog(error.to_string()))?;
        Ok(Self { options, http })
    }

    /// Inspect a cached catalog without performing network I/O.
    #[must_use]
    pub fn inspect_cached_catalog(&self) -> CachedValue<CatalogDocument> {
        let path = self.options.cache_dir.join("catalog.json");
        if self.options.disabled {
            return CachedValue {
                value: None,
                state: CatalogCacheState::Disabled,
                age: None,
                path,
            };
        }
        let age = fs::metadata(&path)
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok());
        let Some(age) = age else {
            return CachedValue {
                value: None,
                state: CatalogCacheState::Missing,
                age: None,
                path,
            };
        };
        let state = if age <= self.options.fresh_for.min(self.options.max_stale) {
            CatalogCacheState::Fresh
        } else if age <= self.options.max_stale {
            CatalogCacheState::Stale
        } else {
            CatalogCacheState::Expired
        };
        if state == CatalogCacheState::Expired {
            return CachedValue {
                value: None,
                state,
                age: Some(age),
                path,
            };
        }
        match self.read_catalog().map(|cache| cache.document) {
            Ok(value) => CachedValue {
                value: Some(value),
                state,
                age: Some(age),
                path,
            },
            Err(_) => CachedValue {
                value: None,
                state: CatalogCacheState::Corrupt,
                age: Some(age),
                path,
            },
        }
    }

    /// Read a cached catalog without performing network I/O.
    ///
    /// # Errors
    ///
    /// Returns an error if no usable cache exists or cached JSON is invalid.
    pub fn cached_catalog(&self) -> Result<CatalogDocument> {
        self.inspect_cached_catalog()
            .value
            .ok_or_else(|| unavailable("no usable catalog cache"))
    }

    /// Read a cached provider-live snapshot without performing network I/O.
    ///
    /// # Errors
    ///
    /// Returns an error if the provider ID is invalid, no usable cache exists or cached JSON is
    /// invalid.
    pub fn cached_live_snapshot(&self, provider_id: &str) -> Result<LiveCatalogSnapshot> {
        check_provider(provider_id)?;
        let path = self
            .options
            .cache_dir
            .join(format!("live-{provider_id}.json"));
        if self.options.disabled || !cache_is_usable_stale(&path, self.options.max_stale) {
            return Err(unavailable("no usable live cache"));
        }
        decode_live(&read_cache(&path)?, provider_id)
    }

    fn read_catalog(&self) -> Result<CachedCatalog> {
        let cache: CachedCatalog =
            serde_json::from_slice(&read_cache(&self.options.cache_dir.join("catalog.json"))?)
                .map_err(Error::Json)?;
        // Legacy catalog.json documents have no validators. They remain readable offline,
        // but can never justify a conditional request.
        if let Some(http) = &cache.http
            && http.url != self.catalog_url()?.as_str()
        {
            return Err(unavailable("catalog cache endpoint changed"));
        }
        check_catalog(&cache.document)?;
        Ok(cache)
    }

    fn catalog_url(&self) -> Result<reqwest::Url> {
        let base = self.options.base_url.trim_end_matches('/');
        if base.ends_with("/v1/catalog.json") {
            self.endpoint("")
        } else if base == DEFAULT_REMOTE_CATALOG_URL {
            self.endpoint("/v1/catalog.json")
        } else {
            // Existing custom API roots retain their historical contract.
            self.endpoint("/api/v1/catalog")
        }
    }

    fn endpoint(&self, path: &str) -> Result<reqwest::Url> {
        let url = reqwest::Url::parse(&format!(
            "{}{path}",
            self.options.base_url.trim_end_matches('/')
        ))
        .map_err(|_| unavailable("invalid catalog endpoint"))?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(unavailable("expected a public catalog endpoint"));
        }
        Ok(url)
    }

    /// Fetch the merged remote catalog, using a bounded cache fallback.
    ///
    /// # Errors
    ///
    /// Returns an error if remote overlays are disabled, or if no usable cache exists and the
    /// catalog cannot be fetched or written to the cache.
    pub async fn fetch_catalog(&self) -> Result<CatalogDocument> {
        if self.options.disabled {
            return Err(unavailable("remote model catalog is disabled"));
        }
        if cache_is_fresh(
            &self.options.cache_dir.join("catalog.json"),
            self.options.fresh_for.min(self.options.max_stale),
        ) && let Ok(document) = self.cached_catalog()
        {
            return Ok(document);
        }
        self.refresh_catalog()
            .await
            .or_else(|error| self.cached_catalog().map_err(|_| error))
    }

    /// Revalidate the catalog even if fresh. Never report offline reuse as a refresh.
    ///
    /// # Errors
    ///
    /// Returns an error when disabled, revalidation fails, or the cache cannot be published.
    pub async fn refresh_catalog(&self) -> Result<CatalogDocument> {
        if self.options.disabled {
            return Err(unavailable("remote model catalog is disabled"));
        }
        let url = self.catalog_url()?;
        let mut request = self.http.get(url.clone());
        let cached = self.read_catalog().ok();
        let mut conditional = false;
        if let Some(http) = cached.as_ref().and_then(|cache| cache.http.as_ref()) {
            for (name, value) in [
                (header::IF_NONE_MATCH, &http.etag),
                (header::IF_MODIFIED_SINCE, &http.modified),
            ] {
                if let Some(value) = value.as_deref().filter(|value| valid_validator(value)) {
                    request = request.header(name, value);
                    conditional = true;
                }
            }
        }
        let response = request
            .send()
            .await
            .map_err(|_| unavailable("catalog request failed"))?;
        let mut http = Validators::new(url, response.headers());
        let document = if response.status() == StatusCode::NOT_MODIFIED && conditional {
            // Use exactly the representation whose validators were sent, not a second disk read.
            let cache = cached.ok_or_else(|| unavailable("missing conditional cache"))?;
            if let Some(previous) = cache.http {
                if let (Some(sent), Some(received)) = (&previous.etag, &http.etag)
                    && sent.trim_start_matches("W/") != received.trim_start_matches("W/")
                {
                    return Err(unavailable("catalog validator mismatch"));
                }
                http.etag = http.etag.or(previous.etag);
                http.modified = http.modified.or(previous.modified);
            }
            cache.document
        } else {
            let document = serde_json::from_slice(&bounded_body(response).await?)
                .map_err(|_| unavailable("invalid catalog JSON"))?;
            check_catalog(&document)?;
            document
        };
        let cache = CachedCatalog {
            document,
            http: Some(http),
        };
        publish(
            &self.options.cache_dir.join("catalog.json"),
            &serde_json::to_vec(&cache).map_err(Error::Json)?,
        )?;
        Ok(cache.document)
    }

    /// Fetch a provider live snapshot, using a bounded cache fallback.
    ///
    /// # Errors
    ///
    /// Returns an error if remote overlays are disabled, the provider ID is invalid, or no usable
    /// cache exists and the snapshot cannot be fetched or written to the cache.
    pub async fn fetch_live_snapshot(&self, provider_id: &str) -> Result<LiveCatalogSnapshot> {
        if self.options.disabled {
            return Err(unavailable("remote model catalog is disabled"));
        }
        check_provider(provider_id)?;
        let path = self
            .options
            .cache_dir
            .join(format!("live-{provider_id}.json"));
        if cache_is_fresh(&path, self.options.fresh_for)
            && let Ok(snapshot) = self.cached_live_snapshot(provider_id)
        {
            return Ok(snapshot);
        }
        let result: Result<LiveCatalogSnapshot> = async {
            let url = self.endpoint(&format!("/api/v1/live/{provider_id}"))?;
            let response = self
                .http
                .get(url)
                .send()
                .await
                .map_err(|_| unavailable("live catalog request failed"))?;
            let body = bounded_body(response).await?;
            let snapshot = decode_live(&body, provider_id)?;
            publish(&path, &body)?;
            Ok(snapshot)
        }
        .await;
        result.or_else(|error| self.cached_live_snapshot(provider_id).map_err(|_| error))
    }
}

// Keep catalog.json readable as a bare CatalogDocument. The private field is written
// only from response headers, never from the network JSON. One rename commits both.
#[derive(serde::Deserialize, serde::Serialize)]
struct CachedCatalog {
    #[serde(rename = "_bcode_http_v1", default)]
    http: Option<Validators>,
    #[serde(flatten)]
    document: CatalogDocument,
}

#[derive(serde::Deserialize, serde::Serialize)]
struct Validators {
    url: String,
    etag: Option<String>,
    modified: Option<String>,
}

impl Validators {
    fn new(url: reqwest::Url, headers: &header::HeaderMap) -> Self {
        let get = |name: header::HeaderName| {
            headers
                .get(name)?
                .to_str()
                .ok()
                .filter(|value| valid_validator(value))
                .map(str::to_owned)
        };
        Self {
            url: url.into(),
            etag: get(header::ETAG),
            modified: get(header::LAST_MODIFIED),
        }
    }
}

fn valid_validator(value: &str) -> bool {
    !value.trim().is_empty()
        && value.trim() != "*"
        && value.len() <= 1024
        && header::HeaderValue::from_str(value).is_ok()
}

fn unavailable(reason: &str) -> Error {
    Error::RemoteCatalog(reason.to_owned())
}

fn check_provider(id: &str) -> Result<()> {
    if id.is_empty()
        || matches!(id, "." | "..")
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err(unavailable("invalid provider id"));
    }
    Ok(())
}

fn check_catalog(document: &CatalogDocument) -> Result<()> {
    if document.schema_version != bcode_model_catalog_models::SCHEMA_VERSION
        || document.catalog_revision.trim().is_empty()
    {
        return Err(unavailable(
            "unsupported catalog schema or missing revision",
        ));
    }
    for id in document.providers.keys() {
        check_provider(id)?;
    }
    crate::validate_catalog(document).map_err(|_| unavailable("invalid catalog metadata"))
}

fn decode_live(body: &[u8], provider_id: &str) -> Result<LiveCatalogSnapshot> {
    let snapshot: LiveCatalogSnapshot =
        serde_json::from_slice(body).map_err(|_| unavailable("invalid live snapshot"))?;
    if snapshot.schema_version != bcode_model_catalog_models::LIVE_SNAPSHOT_SCHEMA_VERSION
        || snapshot.provider_id != provider_id
    {
        return Err(unavailable("incompatible live snapshot"));
    }
    Ok(snapshot)
}

async fn bounded_body(mut response: reqwest::Response) -> Result<Vec<u8>> {
    if response.status() != StatusCode::OK {
        return Err(unavailable("unexpected catalog response status"));
    }
    if response
        .content_length()
        .is_some_and(|len| len > MAX_CACHED_JSON_BYTES)
    {
        return Err(unavailable("catalog exceeds size limit"));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| unavailable("catalog body read failed"))?
    {
        if chunk.len() as u64 > MAX_CACHED_JSON_BYTES - body.len() as u64 {
            return Err(unavailable("catalog exceeds size limit"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn publish(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    if bytes.len() as u64 > MAX_CACHED_JSON_BYTES {
        return Err(unavailable("catalog exceeds size limit"));
    }
    let dir = path
        .parent()
        .ok_or_else(|| unavailable("missing cache directory"))?;
    fs::create_dir_all(dir)?;
    let temporary = dir.join(format!(
        ".catalog-{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = fs::File::create_new(&temporary)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result.map_err(Error::from)
}

/// Overlay remote catalog data onto a bundled catalog document.
///
/// Support declarations in `remote` are not applied: existing entries keep their own, and new
/// entries have none.
pub fn overlay_remote_catalog(local: &mut CatalogDocument, remote: &CatalogDocument) {
    let mut remote = remote.clone();
    stamp_missing_pricing_revisions(&mut remote);
    for (provider_id, remote_provider) in &remote.providers {
        if let Some(local_provider) = local.providers.get_mut(provider_id) {
            overlay_provider(local_provider, remote_provider);
        } else {
            let mut provider = remote_provider.clone();
            for entry in provider.models.values_mut() {
                mark_remote_only(entry);
            }
            local.providers.insert(provider_id.clone(), provider);
        }
    }
}

/// Overlay remote live snapshots onto a catalog document.
pub fn overlay_remote_live(local: &mut CatalogDocument, snapshots: &[LiveCatalogSnapshot]) {
    merge_live_snapshots(local, snapshots);
    for snapshot in snapshots {
        if let Some(provider) = local.providers.get_mut(&snapshot.provider_id) {
            for model in provider.models.values_mut() {
                if let Some(live) = &mut model.live
                    && live.source.as_deref() == Some("provider_live")
                {
                    live.source = Some("remote_provider_live".to_string());
                }
            }
        }
    }
}

/// Replace `local` when the remote catalog sets a value; an absent value keeps the local one.
fn overlay_option<T: Clone>(local: &mut Option<T>, remote: Option<&T>) {
    if let Some(remote) = remote {
        *local = Some(remote.clone());
    }
}

// The overlays below name every field of the remote record. A new field therefore does not compile
// until this module decides whether a downloaded catalog may change it.
fn overlay_provider(local: &mut ProviderCatalog, remote: &ProviderCatalog) {
    let ProviderCatalog {
        // Identity and integration of the provider belong to the installed Bcode.
        provider_id: _,
        kind: _,
        display_name,
        website_url,
        default_model_id,
        default_codex_model_id,
        fallback_model_ids,
        defaults,
        error_handling,
        models,
    } = remote;
    local.display_name.clone_from(display_name);
    overlay_option(&mut local.website_url, website_url.as_ref());
    overlay_option(&mut local.default_model_id, default_model_id.as_ref());
    overlay_option(
        &mut local.default_codex_model_id,
        default_codex_model_id.as_ref(),
    );
    // Remote inventory supplements the embedded offline baseline; a partial refresh must not
    // remove known fallback choices or change their stable ordering.
    for model_id in fallback_model_ids {
        if !local.fallback_model_ids.contains(model_id) {
            local.fallback_model_ids.push(model_id.clone());
        }
    }
    overlay_option(&mut local.defaults, defaults.as_ref());
    overlay_error_handling(&mut local.error_handling, error_handling);

    for (model_id, remote_entry) in models {
        let matching_key = matching_local_model_key(local, model_id);
        if let Some(matching_key) = matching_key {
            let local_entry = local
                .models
                .get_mut(&matching_key)
                .expect("matching model key came from this provider");
            if matching_key == *model_id {
                overlay_entry(local_entry, remote_entry);
            } else {
                // A remote deployment/profile id may match an embedded canonical model alias.
                // Preserve the canonical model's newer semantic metadata instead of allowing a
                // broad or stale deployment record to shadow it as a separate exact entry.
                local_entry.aliases.insert(model_id.clone());
            }
        } else {
            let mut entry = remote_entry.clone();
            mark_remote_only(&mut entry);
            local.models.insert(model_id.clone(), entry);
        }
    }
}

/// Overlay error patterns by ID.
///
/// A remote pattern replaces the local one with its ID, which can also turn it off through
/// `enabled_by_default`. Local patterns that the remote catalog does not name stay.
fn overlay_error_handling(
    local: &mut ProviderErrorHandlingMetadata,
    remote: &ProviderErrorHandlingMetadata,
) {
    let ProviderErrorHandlingMetadata {
        recoverable_error_patterns,
    } = remote;
    for pattern in recoverable_error_patterns {
        if let Some(existing) = local
            .recoverable_error_patterns
            .iter_mut()
            .find(|existing| existing.id == pattern.id)
        {
            existing.clone_from(pattern);
        } else {
            local.recoverable_error_patterns.push(pattern.clone());
        }
    }
}

pub fn matching_local_model_key(local: &ProviderCatalog, model_id: &str) -> Option<String> {
    if local.models.contains_key(model_id) {
        return Some(model_id.to_string());
    }
    local
        .models
        .iter()
        .filter_map(|(key, entry)| {
            entry
                .aliases
                .iter()
                .filter_map(|alias| alias_match_specificity(alias, model_id))
                .max()
                .map(|specificity| (specificity, key))
        })
        .max_by_key(|(specificity, _key)| *specificity)
        .map(|(_specificity, key)| key.clone())
}

fn alias_match_specificity(alias: &str, model_id: &str) -> Option<usize> {
    if alias == model_id {
        return Some(usize::MAX);
    }
    if let Some(needle) = alias
        .strip_prefix('*')
        .and_then(|value| value.strip_suffix('*'))
    {
        return model_id.contains(needle).then_some(needle.len());
    }
    if let Some(suffix) = alias.strip_prefix('*') {
        return model_id.ends_with(suffix).then_some(suffix.len());
    }
    alias
        .strip_suffix('*')
        .filter(|prefix| model_id.starts_with(prefix))
        .map(str::len)
}

fn overlay_entry(local: &mut ModelCatalogEntry, remote: &ModelCatalogEntry) {
    let ModelCatalogEntry {
        // Inventory is not evidence of support. Keep local decisions and target membership.
        model_id: _,
        bcode_support: _,
        supported_by: _,
        unsupported_by: _,
        display_name,
        aliases,
        status,
        context_window,
        max_output_tokens,
        max_image_input_base64_bytes,
        family,
        provider_model_kind,
        replaced_by,
        notes,
        documentation_url,
        pricing,
        capabilities,
        reasoning,
        api_surface,
        thinking_mode,
        deployments,
        live,
        source,
    } = remote;
    local.display_name.clone_from(display_name);
    local.aliases.extend(aliases.iter().cloned());
    local.status = *status;
    overlay_option(&mut local.context_window, context_window.as_ref());
    overlay_option(&mut local.max_output_tokens, max_output_tokens.as_ref());
    overlay_option(
        &mut local.max_image_input_base64_bytes,
        max_image_input_base64_bytes.as_ref(),
    );
    overlay_option(&mut local.family, family.as_ref());
    overlay_option(&mut local.provider_model_kind, provider_model_kind.as_ref());
    overlay_option(&mut local.replaced_by, replaced_by.as_ref());
    overlay_option(&mut local.notes, notes.as_ref());
    overlay_option(&mut local.documentation_url, documentation_url.as_ref());
    overlay_option(&mut local.pricing, pricing.as_ref());
    overlay_capabilities(&mut local.capabilities, capabilities);
    overlay_reasoning(&mut local.reasoning, reasoning.as_ref());
    overlay_option(&mut local.api_surface, api_surface.as_ref());
    overlay_option(&mut local.thinking_mode, thinking_mode.as_ref());
    for deployment in deployments {
        if let Some(existing) = local
            .deployments
            .iter_mut()
            .find(|existing| existing.target == deployment.target)
        {
            overlay_deployment(existing, deployment);
        }
    }
    local.live = Some(remote_live_metadata(live.clone().unwrap_or_default()));
    let CatalogSourceMetadata {
        pricing,
        metadata,
        last_verified_at,
    } = source;
    overlay_option(&mut local.source.pricing, pricing.as_ref());
    overlay_option(&mut local.source.metadata, metadata.as_ref());
    overlay_option(
        &mut local.source.last_verified_at,
        last_verified_at.as_ref(),
    );
}

fn overlay_deployment(local: &mut ModelDeployment, remote: &ModelDeployment) {
    let ModelDeployment {
        target: _,
        context_window,
        max_output_tokens,
        capabilities,
        reasoning,
        // Local on purpose: a downloaded catalog must not make Bcode send reasoning anywhere.
        reasoning_replay: _,
        pricing,
    } = remote;
    overlay_option(&mut local.context_window, context_window.as_ref());
    overlay_option(&mut local.max_output_tokens, max_output_tokens.as_ref());
    overlay_capabilities(&mut local.capabilities, capabilities);
    overlay_reasoning(&mut local.reasoning, reasoning.as_ref());
    overlay_option(&mut local.pricing, pricing.as_ref());
}

/// Add the remote capabilities. An absent flag reads as `false`, so it cannot remove one.
fn overlay_capabilities(local: &mut CatalogCapabilities, remote: &CatalogCapabilities) {
    let min_prefix_tokens = remote
        .prompt_cache_min_prefix_tokens
        .or(local.prompt_cache_min_prefix_tokens);
    *local = crate::merge_capabilities(local, remote);
    local.prompt_cache_min_prefix_tokens = min_prefix_tokens;
}

fn overlay_reasoning(local: &mut Option<CatalogReasoning>, remote: Option<&CatalogReasoning>) {
    if let Some(remote) = remote {
        *local = Some(merge_reasoning(local.as_ref(), remote));
    }
}

fn merge_reasoning(
    local: Option<&CatalogReasoning>,
    remote: &CatalogReasoning,
) -> CatalogReasoning {
    let mut merged = local.cloned().unwrap_or_default();
    let CatalogReasoning {
        effort_values,
        default_effort,
        summary_values,
        default_summary,
        raw_reasoning_supported,
    } = remote;
    merged.effort_values.extend(effort_values.iter().cloned());
    overlay_option(&mut merged.default_effort, default_effort.as_ref());
    merged.summary_values.extend(summary_values.iter().cloned());
    overlay_option(&mut merged.default_summary, default_summary.as_ref());
    merged.raw_reasoning_supported |= raw_reasoning_supported;
    merged
}

fn mark_remote_only(entry: &mut ModelCatalogEntry) {
    entry.bcode_support = bcode_model_catalog_models::BcodeSupportStatus::Unknown;
    entry.supported_by.clear();
    entry.unsupported_by.clear();
    entry.deployments.clear();
    entry.live = Some(remote_live_metadata(entry.live.clone().unwrap_or_default()));
}

fn remote_live_metadata(mut live: LiveModelMetadata) -> LiveModelMetadata {
    live.source = Some(match live.source.as_deref() {
        Some("provider_live") => "remote_provider_live".to_string(),
        Some(source) if source.starts_with("remote_") => source.to_string(),
        Some(source) => format!("remote_{source}"),
        None => "remote_catalog".to_string(),
    });
    live
}

fn read_cache(path: &Path) -> Result<Vec<u8>> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(unavailable("invalid cache file"));
    }
    let file = fs::File::open(path)?;
    if file.metadata()?.len() > MAX_CACHED_JSON_BYTES {
        return Err(Error::RemoteCatalog(
            "cached catalog exceeds size limit".to_string(),
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_CACHED_JSON_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CACHED_JSON_BYTES {
        return Err(Error::RemoteCatalog(
            "cached catalog exceeds size limit".to_string(),
        ));
    }
    Ok(bytes)
}

fn cache_is_fresh(path: &Path, fresh_for: Duration) -> bool {
    cache_age(path).is_some_and(|age| age <= fresh_for)
}

fn cache_is_usable_stale(path: &Path, max_stale: Duration) -> bool {
    cache_age(path).is_some_and(|age| age <= max_stale)
}

fn cache_age(path: &Path) -> Option<Duration> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    modified.elapsed().ok()
}

fn default_cache_dir() -> PathBuf {
    if let Ok(value) = std::env::var("XDG_CACHE_HOME")
        && !value.trim().is_empty()
    {
        return PathBuf::from(value).join("bcode/model-catalog/remote");
    }
    if let Ok(value) = std::env::var("HOME")
        && !value.trim().is_empty()
    {
        return PathBuf::from(value).join(".cache/bcode/model-catalog/remote");
    }
    std::env::temp_dir().join("bcode/model-catalog/remote")
}

#[cfg(test)]
mod tests;
