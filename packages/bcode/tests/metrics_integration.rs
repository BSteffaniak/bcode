#![cfg(feature = "metrics")]

use bcode::telemetry::{SdkMetricsLayer, metric_names};
use bcode_metrics::MetricsRegistry;
use tracing_subscriber::layer::SubscriberExt as _;

#[test]
fn sdk_metrics_layer_records_stable_operational_metrics_without_sensitive_labels() {
    let registry = MetricsRegistry::in_memory();
    let layer = SdkMetricsLayer::new(registry.clone());
    let subscriber = tracing_subscriber::registry().with(layer);

    tracing::subscriber::with_default(subscriber, || {
        let request = tracing::info_span!(
            target: "bcode::sdk",
            "bcode.model_request",
            session_id = "sensitive-session",
            provider_id = "provider",
            model_id = "model",
            streaming = true,
        );
        let _request = request.enter();
        let tool = tracing::info_span!(
            target: "bcode::sdk",
            "bcode.tool_call",
            turn_id = "sensitive-turn",
            tool_call_id = "sensitive-call",
            tool_name = "search",
        );
        drop(tool.enter());
        tracing::info!(
            target: "bcode::sdk",
            event = "bcode.retry_scheduled",
            provider_id = "provider",
            model_id = "model",
            delay_ms = 17_u64,
        );
        tracing::info!(
            target: "bcode::sdk",
            event = "bcode.cache_lookup",
            provider_id = "provider",
            model_id = "model",
            cache_hit = true,
        );
        tracing::info!(
            target: "bcode::sdk",
            event = "bcode.usage",
            provider_id = "provider",
            input_tokens = 3_u64,
            output_tokens = 5_u64,
            total_tokens = 8_u64,
            cached_input_tokens = 1_u64,
            cache_write_input_tokens = 2_u64,
            reasoning_tokens = 4_u64,
            usage_available = true,
        );
        tracing::info!(
            target: "bcode::sdk",
            event = "bcode.cost_estimate",
            provider_id = "provider",
            model_id = "model",
            currency = "USD",
            total_micros = 41_u64,
            pricing_source = "provider_api",
            cost_available = true,
            estimated = true,
        );
        tracing::info!(
            target: "bcode::sdk",
            event = "bcode.rate_limit",
            limiter_id = "application",
            provider_id = "provider",
            model_id = "model",
            retry_at_unix = 123_u64,
            reset_available = true,
        );
        tracing::info!(
            target: "bcode::sdk",
            event = "bcode.error",
            error_origin = "provider",
            provider_error_category = "rate_limit",
            provider_error_code = "safe-code",
            request_id = "safe-request",
        );
        tracing::info!(
            target: "bcode::sdk",
            event = "bcode.cancellation",
            provider_id = "provider",
        );
    });

    let report = registry.report();
    assert_eq!(report.snapshot.counters[metric_names::MODEL_REQUESTS], 1);
    assert_eq!(report.snapshot.counters[metric_names::TOOL_CALLS], 1);
    assert_eq!(report.snapshot.counters[metric_names::RETRIES], 1);
    assert_eq!(report.snapshot.counters[metric_names::CACHE_LOOKUPS], 1);
    assert_eq!(report.snapshot.counters[metric_names::TOTAL_TOKENS], 8);
    assert_eq!(report.snapshot.counters[metric_names::COST_MICROS], 41);
    assert_eq!(report.snapshot.counters[metric_names::RATE_LIMITS], 2);
    assert_eq!(report.snapshot.counters[metric_names::ERRORS], 1);
    assert_eq!(report.snapshot.counters[metric_names::CANCELLATIONS], 1);
    assert_eq!(report.snapshot.gauges[metric_names::ACTIVE_STREAMS], 0);
    assert_eq!(
        report.snapshot.histograms[metric_names::RETRY_DELAY_MS].sum,
        17
    );
    assert!(
        report
            .snapshot
            .histograms
            .contains_key(metric_names::MODEL_REQUEST_LATENCY_MS)
    );
    assert!(
        report
            .snapshot
            .histograms
            .contains_key(metric_names::TOOL_CALL_LATENCY_MS)
    );
    for event in report.events {
        for forbidden in [
            "session_id",
            "turn_id",
            "tool_call_id",
            "prompt",
            "message",
            "cache_key",
            "request_id",
            "provider_error_code",
        ] {
            assert!(!event.labels.contains_key(forbidden), "leaked {forbidden}");
        }
    }
}

#[test]
fn sdk_metrics_layer_records_unavailable_usage_and_cost_honestly() {
    let registry = MetricsRegistry::in_memory();
    let subscriber = tracing_subscriber::registry().with(SdkMetricsLayer::new(registry.clone()));
    tracing::subscriber::with_default(subscriber, || {
        tracing::info!(
            target: "bcode::sdk",
            event = "bcode.usage",
            provider_id = "provider",
            usage_available = false,
        );
        tracing::info!(
            target: "bcode::sdk",
            event = "bcode.cost_estimate",
            provider_id = "provider",
            model_id = "model",
            currency = "",
            total_micros = 0_u64,
            pricing_source = "unavailable",
            cost_available = false,
            estimated = true,
        );
    });
    let snapshot = registry.snapshot();
    assert_eq!(snapshot.counters[metric_names::USAGE_UNAVAILABLE], 1);
    assert_eq!(snapshot.counters[metric_names::COST_UNAVAILABLE], 1);
    assert!(!snapshot.counters.contains_key(metric_names::COST_MICROS));
}

#[cfg(feature = "testing")]
mod cache_store_failures {
    use super::*;
    use bcode::{
        Agent, AgentTurnRequest, BcodeError, GenerateTextResponse, InMemoryModelResponseCache,
        ModelResponseCache, ModelResponseCacheReservation, ModelResponseCacheStatus,
        ModelResponseCacheStoreFuture,
        testing::{ScriptedProvider, ScriptedProviderTurn},
    };
    use std::{num::NonZeroUsize, sync::Arc, time::Duration};

    const SECRET: &str = "secret-adapter-text";

    #[derive(Debug, Clone, Copy)]
    enum Failure {
        /// Another party revokes the reservation just before storage.
        Revoked,
        Error,
        Panic,
        AsyncError,
        AsyncPanic,
    }

    /// In-memory cache whose storage fails as told.
    struct FailingStore {
        inner: InMemoryModelResponseCache,
        failure: Failure,
    }

    impl ModelResponseCache for FailingStore {
        fn get(&self, request: &AgentTurnRequest) -> bcode::Result<Option<GenerateTextResponse>> {
            self.inner.get(request)
        }

        fn put(&self, _: &AgentTurnRequest, _: &GenerateTextResponse) -> bcode::Result<()> {
            unreachable!("the SDK stores through the reservation")
        }

        fn get_reserved(
            &self,
            request: &AgentTurnRequest,
            reservation: &ModelResponseCacheReservation,
        ) -> bcode::Result<Option<GenerateTextResponse>> {
            self.inner.get_reserved(request, reservation)
        }

        fn put_reserved(
            &self,
            request: &AgentTurnRequest,
            response: &GenerateTextResponse,
            reservation: &ModelResponseCacheReservation,
        ) -> bcode::Result<()> {
            match self.failure {
                Failure::Revoked => {
                    self.inner.invalidate_all()?;
                    self.inner.put_reserved(request, response, reservation)
                }
                Failure::Error => Err(BcodeError::Cache(SECRET.to_owned())),
                _ => panic!("{SECRET}"),
            }
        }

        fn put_reserved_async<'a>(
            &'a self,
            _: &'a AgentTurnRequest,
            _: &'a GenerateTextResponse,
            _: &'a ModelResponseCacheReservation,
        ) -> Option<ModelResponseCacheStoreFuture<'a>> {
            match self.failure {
                Failure::AsyncError => Some(Box::pin(async {
                    Err(BcodeError::Cache(SECRET.to_owned()))
                })),
                Failure::AsyncPanic => Some(Box::pin(async { panic!("{SECRET}") })),
                _ => None,
            }
        }

        fn abort_reserved(
            &self,
            request: &AgentTurnRequest,
            reservation: &ModelResponseCacheReservation,
        ) {
            self.inner.abort_reserved(request, reservation);
        }
    }

    #[tokio::test]
    async fn failed_store_is_counted_by_category_without_adapter_text() {
        for (failure, category) in [
            (Failure::Revoked, "ownership_lost"),
            (Failure::Error, "adapter_error"),
            (Failure::Panic, "panic"),
            (Failure::AsyncError, "adapter_error"),
            (Failure::AsyncPanic, "panic"),
        ] {
            let registry = MetricsRegistry::in_memory();
            let subscriber =
                tracing_subscriber::registry().with(SdkMetricsLayer::new(registry.clone()));
            let _subscriber = tracing::subscriber::set_default(subscriber);
            let agent = Agent::builder()
                .response_cache(Arc::new(FailingStore {
                    inner: InMemoryModelResponseCache::new(
                        Duration::from_secs(60),
                        NonZeroUsize::MIN,
                    ),
                    failure,
                }))
                .build();
            let mut provider = ScriptedProvider::new([ScriptedProviderTurn::complete_text("paid")]);
            let response = agent
                .generate_text_with_provider(&mut provider, "store")
                .await
                .expect("a failed store never fails an answered call");
            assert_eq!(response.text, "paid", "{failure:?}");
            assert_eq!(response.cache_status, ModelResponseCacheStatus::Bypassed);

            let report = registry.report();
            let counters = &report.snapshot.counters;
            assert_eq!(counters[metric_names::CACHE_STORE_FAILURES], 1);
            assert!(!counters.contains_key(metric_names::CACHE_STORES));
            let categories: Vec<_> = report
                .events
                .iter()
                .filter(|event| event.name == metric_names::CACHE_STORE_FAILURES)
                .map(|event| event.labels["cache_failure"].as_str())
                .collect();
            assert_eq!(categories, [category], "{failure:?}");
            assert!(
                report
                    .events
                    .iter()
                    .all(|event| event.labels.values().all(|value| !value.contains(SECRET)))
            );
        }
    }
}
