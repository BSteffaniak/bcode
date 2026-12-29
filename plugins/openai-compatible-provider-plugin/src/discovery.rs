//! Offline-first model lists with bounded, supplementary provider discovery.

use std::time::Duration;

use bcode_model::{ModelInfo, ModelMetadataSource};
use bcode_model_catalog::ModelCatalog;
use bcode_model_catalog_models::ModelSupportTarget;

use super::{
    ModelResponseItem, Settings, catalog_provider_id, model_ids_with_selected,
    model_infos_from_ids_without_catalog, model_infos_from_items_without_catalog, opencode_go,
    startup,
};

pub const LIVE_TIMEOUT: Duration = Duration::from_secs(2);
pub const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
pub const MAX_LIVE_MODELS: usize = 2048;

/// Identify the provider-owned endpoint, not arbitrary URLs containing `x.ai`.
#[must_use]
pub fn is_xai_provider(base_url: Option<&str>, dialect: Option<&str>) -> bool {
    dialect.is_some_and(|value| {
        value.eq_ignore_ascii_case("xai") || value.eq_ignore_ascii_case("x.ai")
    }) || base_url
        .and_then(|url| reqwest::Url::parse(url).ok())
        .is_some_and(|url| url.host_str() == Some("api.x.ai"))
}

#[cfg(test)]
pub fn recommended_xai_model(
    catalog: &ModelCatalog,
    dialect: super::OpenAiCompatibleDialect,
) -> Option<String> {
    recommended_model(catalog, "xai", dialect)
}

fn recommended_model(
    catalog: &ModelCatalog,
    provider_id: &str,
    dialect: super::OpenAiCompatibleDialect,
) -> Option<String> {
    let provider = catalog.provider(provider_id)?;
    let target = ModelSupportTarget::new(
        provider_id,
        "api_key",
        dialect.metadata_value(),
        Some("bcode"),
    );
    let mut models = catalog.provider_models_for_support_target(provider_id, &target, false);
    models.retain(|model| model.visibility == bcode_model::ModelVisibility::Visible);
    provider
        .default_model_id
        .iter()
        .chain(provider.fallback_model_ids.iter())
        .find(|id| models.iter().any(|model| model.model_id == **id))
        .cloned()
        .or_else(|| models.first().map(|model| model.model_id.clone()))
}

pub fn offline_models(settings: &Settings, selected: Option<&str>) -> Vec<ModelInfo> {
    let catalog = startup::offline_catalog();
    offline_models_with_catalog(settings, selected, catalog.as_ref())
}

pub fn offline_models_with_catalog(
    settings: &Settings,
    selected: Option<&str>,
    catalog: Option<&ModelCatalog>,
) -> Vec<ModelInfo> {
    let ids = model_ids_with_selected(&settings.model_ids, selected);
    let preferred = selected.or(settings.default_model.as_deref());
    let mut configured = model_infos_from_ids_without_catalog(&ids, preferred);
    let Some(provider_id @ ("xai" | "opencode-go")) = catalog_provider_id(settings) else {
        return configured;
    };
    for model in &mut configured {
        model.capabilities.clear();
        if provider_id == "opencode-go" {
            model.cache = bcode_model::ModelCacheInfo::default();
        }
    }
    let mut models = if let Some(catalog) = catalog {
        let target = ModelSupportTarget::new(
            provider_id,
            "api_key",
            settings.dialect.metadata_value(),
            Some("bcode"),
        );
        catalog.merge_provider_models_for_target(
            provider_id,
            configured,
            !settings.model_ids_are_explicit,
            Some(&target),
        )
    } else {
        configured
    };
    let recommended =
        catalog.and_then(|catalog| recommended_model(catalog, provider_id, settings.dialect));
    let default = preferred.or(recommended.as_deref());
    for model in &mut models {
        model.is_default = default == Some(model.model_id.as_str());
    }
    models
}

pub fn merge_live(
    settings: &Settings,
    mut baseline: Vec<ModelInfo>,
    items: Vec<ModelResponseItem>,
    catalog: Option<&ModelCatalog>,
) -> Vec<ModelInfo> {
    let provider_id = catalog_provider_id(settings).unwrap_or("xai");
    // Free promotional models are not offered to third-party agents. Preserve
    // explicit selections already present in the baseline, but do not advertise them.
    let items = if provider_id == "opencode-go" {
        items
            .into_iter()
            .filter(|item| !item.id.ends_with("-free"))
            .collect()
    } else {
        items
    };
    // The Go listing documents limits, pricing, and capabilities per entry, so its live
    // entries keep their declared facts and the catalog merge overlays verified serving
    // quirks. Other providers return IDs only; an ID cannot establish price, context, or
    // tool support, so those entries stay metadata-free.
    let live = if provider_id == "opencode-go" {
        opencode_go::model_infos_from_items(items)
    } else {
        let mut live = model_infos_from_items_without_catalog(items, None);
        for model in &mut live {
            model.is_default = false;
            model.capabilities.clear();
            model.metadata_source = Some(ModelMetadataSource::ProviderLive);
        }
        live
    };
    let target = ModelSupportTarget::new(
        provider_id,
        "api_key",
        settings.dialect.metadata_value(),
        Some("bcode"),
    );
    for model in live {
        let model = catalog.map_or_else(
            || model.clone(),
            |catalog| catalog.enrich_model_for_target(provider_id, model.clone(), &target),
        );
        if let Some(existing) = baseline
            .iter_mut()
            .find(|entry| entry.model_id == model.model_id)
        {
            // Live facts supplement, never erase known catalog metadata or user selection.
            if model.pricing.is_some() {
                existing.pricing = model.pricing;
            }
            if model.context_window.is_some() {
                existing.context_window = model.context_window;
            }
            if model.max_output_tokens.is_some() {
                existing.max_output_tokens = model.max_output_tokens;
            }
            // Go listings also declare capabilities, cache behavior, and reasoning shape;
            // merge those additively so catalog-verified quirks survive.
            if provider_id == "opencode-go" {
                add(&mut existing.capabilities, model.capabilities);
                add(&mut existing.cache.capabilities, model.cache.capabilities);
                add(&mut existing.cache.ttl_seconds, model.cache.ttl_seconds);
                if model.reasoning.is_some() {
                    existing.reasoning = model.reasoning;
                }
            }
        } else {
            baseline.push(model);
        }
    }
    baseline
}

/// Add to a list that is a set by the contract.
fn add<T: Ord>(set: &mut Vec<T>, more: Vec<T>) {
    *set = bcode_model::sorted_set(std::mem::take(set).into_iter().chain(more));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn xai_settings() -> Settings {
        let mut settings = crate::tests::test_settings(
            crate::AuthSettings::ApiKey("fixture".into()),
            crate::OpenAiCompatibleDialect::ChatCompletions,
        );
        settings.catalog_provider_id = Some("xai".into());
        settings.default_model = None;
        settings.model_ids.clear();
        settings.model_ids_are_explicit = false;
        settings
    }

    #[test]
    fn go_offline_baseline_preserves_selection_and_explicit_models() {
        let catalog = ModelCatalog::new(bcode_model_catalog::load_embedded_catalog().unwrap());
        let mut settings = xai_settings();
        settings.catalog_provider_id = Some("opencode-go".into());
        let models = offline_models_with_catalog(&settings, None, Some(&catalog));
        assert_eq!(models.len(), 20);
        assert_eq!(
            models
                .iter()
                .find(|model| model.is_default)
                .unwrap()
                .model_id,
            "glm-5.4"
        );
        let selected =
            offline_models_with_catalog(&settings, Some("fixture-unknown"), Some(&catalog));
        let unknown = selected
            .iter()
            .find(|model| model.model_id == "fixture-unknown")
            .unwrap();
        assert!(unknown.is_default);
        assert_eq!(unknown.capabilities, Vec::new());
        assert!(unknown.context_window.is_none());
        assert_eq!(unknown.cache.capabilities, Vec::new());
        settings.model_ids_are_explicit = true;
        settings.model_ids = vec!["kimi-k3.1-pro".into()];
        let explicit =
            offline_models_with_catalog(&settings, Some("kimi-k3.1-pro"), Some(&catalog));
        assert_eq!(explicit.len(), 1);
        assert!(explicit[0].is_default);
    }

    #[tokio::test]
    async fn go_failed_live_discovery_keeps_offline_baseline_without_retry() {
        let catalog = ModelCatalog::new(bcode_model_catalog::load_embedded_catalog().unwrap());
        for (status, body) in [
            (503, "unavailable"),
            (200, "malformed"),
            (200, r#"{"data":[]}"#),
        ] {
            let (url, worker) = fixture(status, body, Duration::ZERO);
            let mut settings = xai_settings();
            settings.catalog_provider_id = Some("opencode-go".into());
            settings.base_url = url;
            let baseline = offline_models_with_catalog(&settings, None, Some(&catalog));
            let models = crate::resolve_model_candidates_with_catalog(
                &settings,
                "fixture",
                None,
                Some(&catalog),
            )
            .await
            .unwrap();
            assert_eq!(models, baseline);
            assert_eq!(worker.join().unwrap(), 1);
        }
    }

    #[test]
    fn go_live_enrichment_is_supplementary_and_does_not_advertise_free_models() {
        let catalog = ModelCatalog::new(bcode_model_catalog::load_embedded_catalog().unwrap());
        let mut settings = xai_settings();
        settings.catalog_provider_id = Some("opencode-go".into());
        let baseline = offline_models_with_catalog(&settings, Some("glm-5.3"), Some(&catalog));
        assert_eq!(
            merge_live(&settings, baseline.clone(), vec![], Some(&catalog)),
            baseline
        );
        let items = ["glm-5.3", "fixture-new-model", "beam-free"]
            .into_iter()
            .map(|id| ModelResponseItem {
                id: id.into(),
                created: None,
                metadata: std::collections::BTreeMap::new(),
            })
            .collect();
        let models = merge_live(&settings, baseline, items, Some(&catalog));
        assert_eq!(models.len(), 21);
        assert!(!models.iter().any(|model| model.model_id == "beam-free"));
        let unknown = models
            .iter()
            .find(|model| model.model_id == "fixture-new-model")
            .unwrap();
        assert_eq!(unknown.capabilities, Vec::new());
        assert!(unknown.context_window.is_none());
        assert_eq!(unknown.cache.capabilities, Vec::new());
        assert!(!unknown.is_default);
        let known = models
            .iter()
            .find(|model| model.model_id == "glm-5.3")
            .unwrap();
        assert!(known.is_default);
        assert_eq!(known.context_window, Some(1_000_000));
        assert!(
            known
                .capabilities
                .contains(&bcode_model::ModelCapability::ToolCalls)
        );
    }

    #[test]
    fn what_go_declares_of_a_known_model_is_added_once() {
        let catalog = ModelCatalog::new(bcode_model_catalog::load_embedded_catalog().unwrap());
        let mut settings = xai_settings();
        settings.catalog_provider_id = Some("opencode-go".into());
        let baseline = offline_models_with_catalog(&settings, None, Some(&catalog));
        let metadata = serde_json::json!({
            "capabilities": {
                "tools": {"supported": true},
                "reasoning": {"supported": true},
                "structured_output": true,
                "cache": {"implicit": true, "explicit": {"ttl": ["1h", "5m"]}},
            },
            "cost": {"text": {"input": {"price": 1.0, "cache": {"read": 0.1}}}},
        });
        let items = (baseline.iter())
            .map(|model| ModelResponseItem {
                id: model.model_id.clone(),
                created: None,
                metadata: serde_json::from_value(metadata.clone()).unwrap(),
            })
            .collect();
        for model in merge_live(&settings, baseline, items, Some(&catalog)) {
            let id = &model.model_id;
            assert!(bcode_model::sorted_unique(&model.capabilities), "{id}");
            assert!(
                bcode_model::sorted_unique(&model.cache.capabilities),
                "{id}"
            );
            assert!(bcode_model::sorted_unique(&model.cache.ttl_seconds), "{id}");
            assert!(
                (model.capabilities).contains(&bcode_model::ModelCapability::Reasoning),
                "{id}"
            );
        }
    }

    fn read_fixture_headers(reader: &mut impl std::io::Read) -> std::io::Result<bool> {
        use std::io::{Error, ErrorKind};
        let deadline = std::time::Instant::now() + Duration::from_millis(500);
        let mut buffer = [0; 4096];
        let mut request = Vec::new();
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            if std::time::Instant::now() >= deadline {
                return Ok(false);
            }
            match reader.read(&mut buffer) {
                Ok(0) => return Ok(false),
                Ok(read) => {
                    request.extend_from_slice(&buffer[..read]);
                    if request.len() > 16 * 1024 {
                        return Err(Error::new(
                            ErrorKind::InvalidData,
                            "bounded fixture headers",
                        ));
                    }
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    return Ok(false);
                }
                Err(error) => return Err(error),
            }
        }
        Ok(true)
    }

    fn fixture(
        status: u16,
        body: &str,
        delay: Duration,
    ) -> (String, std::thread::JoinHandle<usize>) {
        fixture_with_cancellation(status, body, delay, false)
    }

    fn fixture_with_cancellation(
        status: u16,
        body: &str,
        delay: Duration,
        allow_incomplete_headers: bool,
    ) -> (String, std::thread::JoinHandle<usize>) {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let body = body.to_owned();
        let worker = std::thread::spawn(move || {
            let mut deadline = std::time::Instant::now() + Duration::from_secs(15);
            let mut requests = 0;
            while std::time::Instant::now() < deadline {
                if let Ok((mut stream, _)) = listener.accept() {
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_millis(500)))
                        .unwrap();
                    // Cancellation may drop a connected client before it sends headers.
                    // Bound the worker even when no complete request was received.
                    deadline = deadline
                        .min(std::time::Instant::now() + LIVE_TIMEOUT + Duration::from_millis(400));
                    if !read_fixture_headers(&mut stream).expect("fixture request headers") {
                        assert!(
                            allow_incomplete_headers,
                            "request closed or timed out before complete headers"
                        );
                        continue;
                    }
                    requests += 1;
                    std::thread::sleep(delay);
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status} Fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                } else {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            requests
        });
        (format!("http://{address}"), worker)
    }

    #[test]
    fn fixture_headers_distinguish_complete_cancelled_and_invalid_requests() {
        use std::io::{Cursor, Error, ErrorKind, Read};

        struct ReadError(ErrorKind);
        impl Read for ReadError {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(Error::from(self.0))
            }
        }

        assert!(
            read_fixture_headers(&mut Cursor::new(
                b"GET /models HTTP/1.1\r\nHost: localhost\r\n\r\n"
            ))
            .unwrap()
        );
        assert!(!read_fixture_headers(&mut Cursor::new(b"")).unwrap());
        assert!(!read_fixture_headers(&mut Cursor::new(b"GET /models HTTP/1.1\r\n")).unwrap());
        for kind in [ErrorKind::WouldBlock, ErrorKind::TimedOut] {
            let mut partial = Cursor::new(b"GET /models HTTP/1.1\r\n").chain(ReadError(kind));
            assert!(!read_fixture_headers(&mut partial).unwrap());
        }
        assert_eq!(
            read_fixture_headers(&mut ReadError(ErrorKind::PermissionDenied))
                .unwrap_err()
                .kind(),
            ErrorKind::PermissionDenied
        );
        assert_eq!(
            read_fixture_headers(&mut Cursor::new(vec![b'x'; 16 * 1024 + 1]))
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData
        );
    }

    #[test]
    fn cached_catalog_hydrates_new_ids_prices_and_selected_dialect() {
        use bcode_model_catalog::{RemoteCatalogOptions, load_cached_catalog};
        let cache = tempfile::tempdir().unwrap();
        let options = RemoteCatalogOptions {
            cache_dir: cache.path().to_path_buf(),
            base_url: "unsupported://offline.invalid".into(),
            disabled: false,
            ..RemoteCatalogOptions::disabled()
        };
        let mut document = bcode_model_catalog::load_embedded_catalog().unwrap();
        let provider = document.providers.get_mut("xai").unwrap();
        let original_id = provider.default_model_id.clone().unwrap();
        let mut new = provider.models[&original_id].clone();
        new.model_id = "fixture-cached-responses".into();
        new.display_name = "Cached fixture model".into();
        new.aliases.clear();
        new.supported_by.clear();
        new.deployments
            .retain(|deployment| deployment.target.api_surface == "responses_api");
        new.pricing.as_mut().unwrap().input_micros = Some(123_456);
        provider.models.insert(new.model_id.clone(), new);
        provider.default_model_id = Some("fixture-cached-responses".into());
        let contents = serde_json::to_vec(&document).unwrap();
        let path = cache.path().join("catalog.json");
        std::fs::write(&path, &contents).unwrap();
        let catalog = ModelCatalog::new(load_cached_catalog(options.clone()).unwrap());
        let mut settings = xai_settings();
        settings.dialect = crate::OpenAiCompatibleDialect::ResponsesApi;
        let models = offline_models_with_catalog(&settings, None, Some(&catalog));
        let cached = models
            .iter()
            .find(|model| model.model_id == "fixture-cached-responses")
            .unwrap();
        // A cache can advertise a model and its price, but cannot grant deployment support.
        assert!(!cached.is_default);
        assert_eq!(
            models
                .iter()
                .find(|model| model.is_default)
                .unwrap()
                .model_id,
            original_id
        );
        assert_eq!(
            cached
                .pricing
                .as_ref()
                .unwrap()
                .input
                .as_ref()
                .unwrap()
                .micros,
            123_456
        );
        assert!(
            cached
                .capabilities
                .contains(&bcode_model::ModelCapability::ToolCalls)
        );
        settings.model_ids_are_explicit = true;
        settings.model_ids = vec![original_id.clone()];
        let explicit = offline_models_with_catalog(&settings, Some(&original_id), Some(&catalog));
        assert_eq!(explicit.len(), 1);
        assert_eq!(explicit[0].model_id, original_id);
        assert!(explicit[0].is_default);
        // With trusted deployment metadata, only Responses can use the fixture default.
        let trusted = ModelCatalog::new(document);
        assert_eq!(
            recommended_xai_model(&trusted, settings.dialect).as_deref(),
            Some("fixture-cached-responses")
        );
        settings.dialect = crate::OpenAiCompatibleDialect::ChatCompletions;
        assert_ne!(
            recommended_xai_model(&trusted, settings.dialect).as_deref(),
            Some("fixture-cached-responses")
        );
        assert_eq!(std::fs::read(&path).unwrap(), contents);
        assert_eq!(std::fs::read_dir(cache.path()).unwrap().count(), 1);
        std::fs::write(&path, b"malformed optional cache").unwrap();
        let fallback = ModelCatalog::new(load_cached_catalog(options).unwrap());
        assert!(fallback.provider("xai").is_some());
        assert!(fallback.model("xai", "fixture-cached-responses").is_none());
    }

    #[test]
    fn offline_baseline_preserves_selection_and_unknown_metadata() {
        let settings = xai_settings();
        let models = offline_models(&settings, Some("fixture-remembered"));
        assert!(
            models.len() > 1,
            "bundled xAI baseline must be usable offline"
        );
        let remembered = models
            .iter()
            .find(|model| model.model_id == "fixture-remembered")
            .unwrap();
        assert!(remembered.is_default);
        assert!(remembered.pricing.is_none());
        assert!(remembered.context_window.is_none());
        assert_eq!(remembered.capabilities, Vec::new());
        let recommended =
            recommended_xai_model(&startup::offline_catalog().unwrap(), settings.dialect).unwrap();
        assert!(models.iter().any(|model| model.model_id == recommended));
    }

    #[tokio::test]
    async fn failures_empty_malformed_and_timeout_keep_baseline_without_retry() {
        for (status, body, delay) in [
            (503, "unavailable", Duration::ZERO),
            (200, r#"{"data":[]}"#, Duration::ZERO),
            (200, "malformed", Duration::ZERO),
            (200, r#"{"data":[{}]}"#, Duration::ZERO),
            (
                200,
                r#"{"data":[]}"#,
                LIVE_TIMEOUT + Duration::from_millis(100),
            ),
        ] {
            let (url, worker) = fixture(status, body, delay);
            let mut settings = xai_settings();
            settings.base_url = url;
            let baseline = offline_models(&settings, Some("fixture-remembered"));
            let models =
                crate::resolve_model_candidates(&settings, "fixture", Some("fixture-remembered"))
                    .await
                    .unwrap();
            assert_eq!(models, baseline);
            assert_eq!(worker.join().unwrap(), 1, "must not issue a second fetch");
        }
    }

    #[tokio::test]
    async fn live_ids_supplement_catalog_without_inventing_metadata() {
        // Catalog setup is outside the mock server's request deadline.
        let catalog = startup::offline_catalog().unwrap();
        let (url, worker) = fixture(
            200,
            r#"{"data":[{"id":"fixture-new-model"},{"id":"fixture-new-model"},{"id":" "}]}"#,
            Duration::ZERO,
        );
        let mut settings = xai_settings();
        settings.base_url = url;
        let models = crate::resolve_model_candidates_with_catalog(
            &settings,
            "fixture",
            Some("fixture-remembered"),
            Some(&catalog),
        )
        .await
        .unwrap();
        assert!(models.iter().any(|model| {
            model.model_id == recommended_xai_model(&catalog, settings.dialect).unwrap()
        }));
        assert!(
            models
                .iter()
                .find(|model| model.model_id == "fixture-remembered")
                .unwrap()
                .is_default
        );
        let new = models
            .iter()
            .filter(|model| model.model_id == "fixture-new-model")
            .collect::<Vec<_>>();
        assert_eq!(new.len(), 1);
        assert!(new[0].pricing.is_none());
        assert!(new[0].context_window.is_none());
        assert_eq!(new[0].capabilities, Vec::new());
        assert_eq!(worker.join().unwrap(), 1);
    }

    #[tokio::test]
    async fn explicit_disabled_and_unauthenticated_lists_need_no_fetch() {
        let mut settings = xai_settings();
        settings.base_url = "http://127.0.0.1:1".into();
        settings.live_discovery_disabled = true;
        assert_eq!(
            crate::resolve_model_candidates(&settings, "fixture", None)
                .await
                .unwrap(),
            offline_models(&settings, None)
        );
        settings.live_discovery_disabled = false;
        assert_eq!(
            crate::resolve_model_candidates(&settings, "", None)
                .await
                .unwrap(),
            offline_models(&settings, None)
        );
        settings.model_ids_are_explicit = true;
        settings.model_ids = vec!["fixture-explicit".into()];
        let models = crate::resolve_model_candidates(&settings, "fixture", None)
            .await
            .unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].model_id, "fixture-explicit");
    }

    #[tokio::test]
    async fn discovery_future_can_be_cancelled() {
        let (url, worker) =
            fixture_with_cancellation(200, r#"{"data":[]}"#, Duration::from_millis(200), true);
        let mut settings = xai_settings();
        settings.base_url = url;
        assert!(
            tokio::time::timeout(
                Duration::from_millis(100),
                crate::resolve_model_candidates(&settings, "fixture", None)
            )
            .await
            .is_err()
        );
        assert!(worker.join().unwrap() <= 1);
    }

    #[test]
    fn endpoint_detection_is_not_substring_matching() {
        assert!(is_xai_provider(Some("https://api.x.ai/v1"), None));
        assert!(!is_xai_provider(
            Some("https://api.x.ai.attacker.test/v1"),
            None
        ));
        assert!(!is_xai_provider(Some("https://proxy.test/x.ai"), None));
    }
}
