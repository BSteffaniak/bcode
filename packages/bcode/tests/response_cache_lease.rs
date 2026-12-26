//! Single-flight leases of the in-memory response cache, on Tokio's paused clock.
#![cfg(feature = "testing")]

use bcode::{
    AgentBuilder, AgentTurnRequest, GenerateTextResponse, InMemoryModelResponseCache,
    ModelResponseCache, ModelResponseCacheReservation, ModelResponseCacheStatus,
    testing::{ScriptedProvider, ScriptedProviderTurn},
};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;
use tokio::{
    task,
    time::{Instant, sleep},
};

const LEASE: Duration = Duration::from_secs(30);
/// How long the model takes to answer: several leases.
const SLOW_ANSWER: Duration = Duration::from_secs(100);

fn cache() -> Arc<InMemoryModelResponseCache> {
    Arc::new(
        InMemoryModelResponseCache::new(
            Duration::from_hours(1),
            NonZeroUsize::new(4).expect("positive capacity"),
        )
        .with_single_flight_timeout(LEASE),
    )
}

fn slow_provider() -> ScriptedProvider {
    ScriptedProvider::new([ScriptedProviderTurn::new().delay(SLOW_ANSWER).events([
        bcode::ProviderTurnEvent::TextDelta {
            text: "slow answer".to_owned(),
        },
        bcode::ProviderTurnEvent::TurnFinished {
            stop_reason: bcode::StopReason::EndTurn,
        },
    ])])
}

async fn generate(
    cache: Arc<InMemoryModelResponseCache>,
    mut provider: ScriptedProvider,
) -> GenerateTextResponse {
    AgentBuilder::from_context(
        "00000000-0000-4000-8000-000000000001"
            .parse()
            .expect("fixture ID"),
        "/".into(),
    )
    .model("model")
    .timeout(Duration::from_mins(10))
    .response_cache(cache)
    .build()
    .generate_text_with_provider(&mut provider, "same prompt")
    .await
    .expect("answered call succeeds")
}

#[tokio::test(start_paused = true)]
async fn answer_slower_than_the_lease_is_returned_and_stored() {
    let cache = cache();
    let started = Instant::now();
    let first = generate(cache.clone(), slow_provider()).await;
    assert!(started.elapsed() >= SLOW_ANSWER);
    assert_eq!(first.text, "slow answer");
    assert!(matches!(
        first.cache_status,
        ModelResponseCacheStatus::Stored { .. }
    ));

    let second = generate(cache, ScriptedProvider::new([])).await;
    assert_eq!(second.text, "slow answer");
    assert!(matches!(
        second.cache_status,
        ModelResponseCacheStatus::Hit { .. }
    ));
}

#[tokio::test(start_paused = true)]
async fn second_caller_waits_for_a_request_that_outlives_the_lease() {
    let cache = cache();
    let leader = task::spawn(generate(cache.clone(), slow_provider()));
    sleep(Duration::from_secs(1)).await;
    // An empty script fails the call if this caller ever reaches its provider.
    let follower_provider = ScriptedProvider::new([]);
    let probe = follower_provider.probe();
    let follower = generate(cache, follower_provider).await;
    assert!(matches!(
        follower.cache_status,
        ModelResponseCacheStatus::Hit { .. }
    ));
    assert!(probe.requests().is_empty());
    assert_eq!(leader.await.expect("leader task").text, follower.text);
}

#[tokio::test(start_paused = true)]
async fn invalidation_during_generation_keeps_the_answer_but_not_the_entry() {
    let cache = cache();
    let generation = task::spawn(generate(cache.clone(), slow_provider()));
    sleep(Duration::from_secs(40)).await;
    cache.invalidate_all().expect("invalidate");
    let response = generation.await.expect("generation task");
    assert_eq!(response.text, "slow answer");
    assert_eq!(response.cache_status, ModelResponseCacheStatus::Bypassed);
}

#[tokio::test(start_paused = true)]
async fn lease_without_renewal_passes_to_a_follower() {
    let cache = cache();
    let request = AgentTurnRequest::new("model", "abandoned");
    let owner = ModelResponseCacheReservation::new();
    let follower = ModelResponseCacheReservation::new();
    assert!(
        cache
            .get_reserved(&request, &owner)
            .expect("miss")
            .is_none()
    );
    let interval = cache
        .renew_reserved(&request, &owner)
        .expect("owned lease renews");
    assert!(interval < LEASE);

    let abandoned = Instant::now();
    let lookup = cache
        .get_reserved_async(&request, &follower)
        .expect("asynchronous lookup");
    assert!(lookup.await.expect("replacement miss").is_none());
    let waited = abandoned.elapsed();
    assert!(
        waited >= LEASE - Duration::from_secs(1),
        "waited {waited:?}"
    );
    assert!(cache.renew_reserved(&request, &owner).is_none());
}
