//! Tests of whole routes against local fake providers.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router as AxumRouter};
use brouter_api_models::ChatCompletionRequest;
use brouter_config_models::BrouterConfig;
use brouter_introspection_models::{
    CatalogModel, IntrospectionSnapshot, ModelCatalogSnapshot, SnapshotSource, SnapshotSourceKind,
};
use brouter_provider_models::{ModelCapability, ProviderId};
use brouter_telemetry::TelemetryStore;
use brouter_telemetry_models::{RoutingEvent, RoutingEventKind};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::{
    AppState, ExplainOptions, Route, SessionRoutingState, app_state, build_app,
    build_app_with_api_key_and_introspection, build_runtime_routing_state, explain,
    merge_configured_resource_pools, plan_route,
};

/// A provider that keeps the requests it gets.
#[derive(Clone)]
struct Provider {
    url: String,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl Provider {
    /// Starts a provider that answers a judge request with `judge` and others with "ok".
    async fn start(judge: impl Fn(&Value) -> Response + Clone + Send + Sync + 'static) -> Self {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let app = AxumRouter::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let judge = judge.clone();
                seen.lock().expect("no test panicked").push(body.clone());
                async move {
                    if is_judge_request(&body) {
                        judge(&body)
                    } else if body["stream"] == true {
                        let usage = r#"{"usage":{"prompt_tokens":3,"completion_tokens":2}}"#;
                        format!("data: {usage}\n\ndata: [DONE]\n\n").into_response()
                    } else {
                        answer("ok")
                    }
                }
            }),
        );
        Self::serve(app, requests).await
    }

    /// Starts a provider that never answers.
    async fn hanging() -> Self {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let app = AxumRouter::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                seen.lock().expect("no test panicked").push(body);
                std::future::pending::<Response>()
            }),
        );
        Self::serve(app, requests).await
    }

    async fn serve(app: AxumRouter, requests: Arc<Mutex<Vec<Value>>>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a port should be free");
        let address = listener.local_addr().expect("listener has an address");
        tokio::spawn(async move { axum::serve(listener, app).await });
        Self {
            url: format!("http://{address}/v1"),
            requests,
        }
    }

    /// Starts a provider whose judge chooses `model`.
    async fn choosing(model: &'static str) -> Self {
        Self::start(move |_| {
            answer(&json!({"selected_model": model, "reasoning": "fits"}).to_string())
        })
        .await
    }

    fn requests(&self) -> Vec<Value> {
        self.requests.lock().expect("no test panicked").clone()
    }

    fn judge_requests(&self) -> Vec<Value> {
        let mut requests = self.requests();
        requests.retain(is_judge_request);
        requests
    }
}

fn is_judge_request(body: &Value) -> bool {
    body["messages"][0]["role"] == "system"
}

fn answer(content: &str) -> Response {
    Json(json!({"choices": [{"message": {"role": "assistant", "content": content}}]}))
        .into_response()
}

/// Two providers with one model each and the default judge. Their scores are close,
/// `good` being ahead.
fn config(first: &Provider, second: &Provider) -> Value {
    let model = |provider: &str, quality: u8| {
        json!({
            "provider": provider,
            "model": format!("{provider}-upstream"),
            "context_window": 100_000,
            "input_cost_per_million": 1.0,
            "output_cost_per_million": 1.0,
            "quality": quality,
            "capabilities": ["chat", "reasoning"],
        })
    };
    json!({
        "router": {
            "default_judge": true,
            "metadata": {"allow_fallback_catalog": false, "refresh_interval_ms": 0},
        },
        "providers": {
            "first": {"base_url": first.url},
            "second": {"base_url": second.url},
        },
        "models": {"good": model("first", 72), "fair": model("second", 70)},
    })
}

fn merge(target: &mut Value, changes: &Value) {
    match (target, changes) {
        (Value::Object(target), Value::Object(changes)) => {
            for (key, value) in changes {
                merge(target.entry(key.clone()).or_insert(Value::Null), value);
            }
        }
        (target, changes) => *target = changes.clone(),
    }
}

fn parse(mut config: Value, changes: &Value) -> BrouterConfig {
    merge(&mut config, changes);
    let config = serde_json::from_value(config).expect("test config should be valid");
    brouter_config::validate_config(&config).expect("test config should have no mistakes");
    config
}

fn request(changes: &Value) -> ChatCompletionRequest {
    let mut request = json!({
        "model": "brouter/auto",
        "messages": [{"role": "user", "content": "hello there, zebra"}],
    });
    merge(&mut request, changes);
    serde_json::from_value(request).expect("test request should be valid")
}

async fn post_json(app: &AxumRouter, path: &str, body: &ChatCompletionRequest) -> Response {
    let request = Request::post(path)
        .body(Body::from(
            serde_json::to_vec(body).expect("request should serialize"),
        ))
        .expect("request should build");
    app.clone()
        .oneshot(request)
        .await
        .expect("the app answers every request")
}

async fn chat(app: &AxumRouter, body: &ChatCompletionRequest) -> Response {
    post_json(app, "/v1/chat/completions", body).await
}

async fn body_text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body should be readable");
    String::from_utf8(bytes.to_vec()).expect("body should be text")
}

/// Decides the first route of a new server.
async fn planned(config: &BrouterConfig, request: &ChatCompletionRequest) -> Route {
    planned_by(&state(config), request).await
}

fn state(config: &BrouterConfig) -> AppState {
    let snapshots = merge_configured_resource_pools(config, Vec::new());
    app_state(config, TelemetryStore::memory(), None, snapshots)
}

async fn planned_by(state: &AppState, request: &ChatCompletionRequest) -> Route {
    let session = SessionRoutingState {
        is_first_message: true,
        ..SessionRoutingState::default()
    };
    plan_route(state, &HeaderMap::new(), request, &session, false, None)
        .await
        .expect("a model should be selected")
}

fn header<'a>(response: &'a Response, name: &str) -> Option<&'a str> {
    response.headers().get(name)?.to_str().ok()
}

#[tokio::test]
async fn budgets_of_a_model_hold_for_its_alias_and_variants() {
    let provider = Provider::choosing("good").await;
    let config = parse(
        config(&provider, &provider),
        &json!({
            "router": {"aliases": {"nick": "good"}, "default_judge": false},
            "providers": {"first": {"controls": {"virtual_variants": {
                "reasoning_efforts": ["low"],
            }}}},
            "models": {"good": {"max_estimated_cost": 0.000_001}},
        }),
    );
    let app = build_app(&config, TelemetryStore::memory());

    for model in ["good", "nick", "nick__reasoning_effort_low"] {
        let response = chat(&app, &request(&json!({"model": model}))).await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS, "{model}");
    }
    assert_eq!(provider.requests(), Vec::<Value>::new());
    let response = chat(&app, &request(&json!({}))).await;
    assert_eq!(header(&response, "x-brouter-selected-model"), Some("fair"));
}

#[tokio::test]
async fn the_default_judge_decides_close_cases_with_the_prompt() {
    let provider = Provider::start(|_| {
        answer("Sure:\n```json\n{\"selected_model\": \"fair\", \"reasoning\": \"cheap\"}\n```")
    })
    .await;
    let config = parse(config(&provider, &provider), &json!({}));
    let app = build_app(&config, TelemetryStore::memory());

    let response = chat(&app, &request(&json!({}))).await;

    assert_eq!(header(&response, "x-brouter-selected-model"), Some("fair"));
    assert_eq!(header(&response, "x-brouter-fallback-used"), Some("false"));
    let judged = provider.judge_requests();
    assert_eq!(judged.len(), 1);
    assert!(judged[0]["messages"][1].to_string().contains("zebra"));
    assert!(judged[0]["max_tokens"].as_u64() > Some(0));
}

#[tokio::test]
async fn unusable_answers_keep_the_best_scored_model() {
    for content in [
        r#"{"selected_model": ""}"#,
        r#"{"selected_model": "hidden"}"#,
        "I would take fair.",
    ] {
        let provider = Provider::start(move |_| answer(content)).await;
        let mut base = config(&provider, &provider);
        base["models"]["hidden"] = base["models"]["fair"].clone();
        base["models"]["hidden"]["model"] = json!("hidden-upstream");
        base["models"]["hidden"]["quality"] = json!(69);
        let config = parse(
            base,
            &json!({"router": {"llm_judge": {"model": "good", "shortlist": {"size": 2}}}}),
        );

        let route = planned(&config, &request(&json!({}))).await;

        assert_eq!(route.decision.selected_model.as_str(), "good", "{content}");
        let reasoning = route.decision.reasoning.expect("the failure is recorded");
        assert!(
            reasoning.error.is_some() && !reasoning.overridden,
            "{content}"
        );
        let judged = provider.judge_requests();
        assert_eq!(judged.len(), 3, "each model is asked once");
        assert!(!judged[0]["messages"][1].to_string().contains("hidden"));
    }
}

#[tokio::test]
async fn the_shortlist_follows_its_settings() {
    for (shortlist, is_asked) in [
        (json!({}), true),
        (json!({"min_score": 1.0}), true),
        (json!({"min_score": 1000.0}), false),
        (json!({"deny": [{"models": ["fair"]}]}), false),
        (json!({"deny": [{"models": ["good"]}]}), false),
        (json!({"size": 1}), false),
    ] {
        let provider = Provider::choosing("fair").await;
        let config = parse(
            config(&provider, &provider),
            &json!({"router": {"llm_judge": {"model": "good", "shortlist": shortlist}}}),
        );

        let route = planned(&config, &request(&json!({}))).await;

        assert_eq!(
            !provider.judge_requests().is_empty(),
            is_asked,
            "{shortlist}"
        );
        assert_eq!(route.judge_trigger["fired"], is_asked, "{shortlist}");
        let selected = if is_asked { "fair" } else { "good" };
        assert_eq!(route.decision.selected_model.as_str(), selected);
    }
}

#[tokio::test]
async fn the_judge_keeps_its_budget() {
    // One answer of 1000 tokens costs 0.001 and a little for the prompt.
    for (budget, asked) in [(0.0, 0), (0.0005, 0), (0.0015, 1), (0.003, 2)] {
        let provider = Provider::start(|_| answer("no idea")).await;
        let config = parse(
            config(&provider, &provider),
            &json!({"router": {"llm_judge": {
                "model": "good",
                "output": {"max_tokens": 1000},
                "budget": {"max_estimated_cost": budget},
            }}}),
        );

        planned(&config, &request(&json!({}))).await;

        assert_eq!(provider.judge_requests().len(), asked, "{budget}");
    }
}

#[tokio::test]
async fn the_judge_gets_no_prompt_that_the_profile_keeps_from_it() {
    let judge = Provider::choosing("fair").await;
    let allowed = Provider::choosing("fair").await;
    let mut base = config(&allowed, &allowed);
    base["models"]["judge"] = base["models"]["good"].clone();
    base["models"]["judge"]["provider"] = json!("outside");
    let config = parse(
        base,
        &json!({
            "router": {
                "llm_judge": {"model": "judge"},
                "default_profile": "inside",
                "profiles": {"inside": {"deny": [{"providers": ["outside"]}]}},
            },
            "providers": {"outside": {"base_url": judge.url}},
        }),
    );

    let route = planned(&config, &request(&json!({}))).await;

    assert_eq!(judge.requests(), Vec::<Value>::new());
    assert_eq!(allowed.judge_requests().len(), 1);
    assert_eq!(route.decision.selected_model.as_str(), "fair");
}

#[tokio::test]
async fn a_failing_judge_is_replaced_by_one_of_another_provider() {
    let failing = Provider::start(|_| {
        let body = json!({"choices": [{"message": {"content": "{\"selected_model\": \"fair\"}"}}]});
        (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
    })
    .await;
    let working = Provider::choosing("fair").await;
    let mut base = config(&failing, &working);
    base["models"]["same"] = base["models"]["good"].clone();
    base["models"]["same"]["model"] = json!("other-upstream");
    let config = parse(base, &json!({"router": {"llm_judge": {"model": "good"}}}));

    let route = planned(&config, &request(&json!({}))).await;

    assert_eq!(failing.judge_requests().len(), 1);
    assert_eq!(working.judge_requests().len(), 1);
    let reasoning = route.decision.reasoning.expect("the judge answered");
    assert_eq!(reasoning.model_id.as_str(), "fair");
    assert!(reasoning.overridden && reasoning.error.is_none());
}

#[tokio::test]
async fn a_hanging_judge_is_replaced_and_not_asked_again() {
    let hanging = Provider::hanging().await;
    let working = Provider::choosing("fair").await;
    let config = parse(
        config(&hanging, &working),
        &json!({"router": {"llm_judge": {"model": "good", "timeout_ms": 500}}}),
    );
    let state = state(&config);

    for judged in 1..=2 {
        let route = planned_by(&state, &request(&json!({}))).await;

        let reasoning = route.decision.reasoning.expect("the fallback answered");
        assert_eq!(reasoning.model_id.as_str(), "fair");
        assert_eq!(reasoning.error, None);
        assert_eq!(route.decision.selected_model.as_str(), "fair");
        assert_eq!(hanging.judge_requests().len(), 1, "it is cooling down");
        assert_eq!(working.judge_requests().len(), judged);
    }
    assert!(
        !crate::provider_in_cooldown(&state, &brouter_provider_models::ProviderId::new("first")),
        "it may still answer requests"
    );
}

/// Starts a provider that has to load its model before it judges.
async fn loading(delay: Duration) -> Provider {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    let app = AxumRouter::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            seen.lock().expect("no test panicked").push(body);
            async move {
                tokio::time::sleep(delay).await;
                answer(r#"{"selected_model": "fair"}"#)
            }
        }),
    );
    Provider::serve(app, requests).await
}

#[tokio::test]
async fn a_configured_judge_may_take_the_time_it_is_given() {
    for (timeout_ms, judge) in [(500, "fair"), (30_000, "good")] {
        let local = loading(Duration::from_secs(2)).await;
        let cloud = Provider::choosing("fair").await;
        let config = parse(
            config(&local, &cloud),
            &json!({"router": {"llm_judge": {"model": "good", "timeout_ms": timeout_ms}}}),
        );
        let state = state(&config);

        let route = planned_by(&state, &request(&json!({}))).await;

        let reasoning = route.decision.reasoning.expect("a judge answered");
        assert_eq!(reasoning.error, None);
        assert_eq!(reasoning.model_id.as_str(), judge, "{timeout_ms}");
        assert_eq!(
            cloud.judge_requests().is_empty(),
            judge == "good",
            "the cloud gets the prompt only if the local judge is too slow"
        );
    }
}

#[tokio::test]
async fn without_a_working_judge_the_best_scored_model_stays() {
    let hanging = Provider::hanging().await;
    let config = parse(
        config(&hanging, &hanging),
        &json!({"router": {"llm_judge": {"model": "good", "timeout_ms": 500}}}),
    );
    let state = state(&config);

    let first = planned_by(&state, &request(&json!({}))).await;
    let second = planned_by(&state, &request(&json!({}))).await;

    assert_eq!(first.decision.selected_model.as_str(), "good");
    let failure = first.decision.reasoning.expect("it was asked").error;
    assert!(failure.is_some_and(|error| error.contains("too long")));
    assert_eq!(second.decision.selected_model.as_str(), "good");
    assert_eq!(second.decision.reasoning, None, "nobody is left to ask");
    assert_eq!(second.judge_trigger["fired"], false);
}

#[tokio::test]
async fn nobody_judges_unless_the_user_asks_for_it() {
    let provider = Provider::choosing("fair").await;
    let mut base = config(&provider, &provider);
    base["router"]
        .as_object_mut()
        .expect("the router has settings")
        .remove("default_judge");

    let route = planned(&parse(base, &json!({})), &request(&json!({}))).await;

    assert_eq!(route.decision.selected_model.as_str(), "good");
    assert_eq!(provider.requests(), Vec::<Value>::new());
}

#[tokio::test]
async fn an_unknown_group_is_an_error_that_names_it() {
    let provider = Provider::choosing("fair").await;
    let config = parse(
        config(&provider, &provider),
        &json!({"router": {"groups": {"cheap": ["fair"]}, "default_judge": false}}),
    );
    let app = build_app(&config, TelemetryStore::memory());

    let known = chat(&app, &request(&json!({"model": "group:cheap"}))).await;
    assert_eq!(known.status(), StatusCode::OK);
    assert_eq!(known.headers()["x-brouter-selected-model"], "fair");
    for stream in [false, true] {
        let request = request(&json!({"model": "group:chaep", "stream": stream}));
        let unknown = chat(&app, &request).await;
        assert_eq!(unknown.status(), StatusCode::BAD_REQUEST);
        let body = to_bytes(unknown.into_body(), usize::MAX)
            .await
            .expect("the body should be readable");
        let message = String::from_utf8_lossy(&body);
        assert!(message.contains("chaep"), "{message}");
    }
    assert_eq!(provider.requests().len(), 1);
}

#[tokio::test]
async fn an_attempt_without_known_prices_has_no_known_cost() {
    let provider = Provider::choosing("fair").await;
    for (price, is_known) in [(json!(0.0), true), (json!(null), false)] {
        let config = parse(
            config(&provider, &provider),
            &json!({"models": {
                "good": {"input_cost_per_million": price},
                "fair": {"input_cost_per_million": price},
            }}),
        );
        let telemetry = TelemetryStore::memory();
        let app = build_app(&config, telemetry.clone());
        let request = request(&json!({"metadata": {"session_id": "s"}}));
        assert_eq!(chat(&app, &request).await.status(), StatusCode::OK);

        let costs = events(&telemetry)
            .await
            .into_iter()
            .filter_map(|event| event.payload.get("estimated_cost").cloned())
            .collect::<Vec<_>>();
        assert_ne!(costs, Vec::<Value>::new());
        assert!(
            costs.iter().all(|cost| cost.is_number() == is_known),
            "{costs:?}"
        );
    }
}

/// A session can pay two judged answers and one more answer. Each judge attempt costs
/// 0.001 and each answer 0.0005, as input is free.
fn session_config(provider: &Provider) -> BrouterConfig {
    let price = json!({"input_cost_per_million": 0.0});
    parse(
        config(provider, provider),
        &json!({
            "router": {
                "max_session_estimated_cost": 0.0037,
                "llm_judge": {"model": "good", "output": {"max_tokens": 1000}},
            },
            "models": {"good": price, "fair": price},
        }),
    )
}

#[tokio::test]
async fn the_session_pays_for_the_judge() {
    let provider = Provider::choosing("fair").await;
    let telemetry = TelemetryStore::memory();
    let app = build_app(&session_config(&provider), telemetry.clone());
    let request = request(&json!({"max_tokens": 500, "metadata": {"session_id": "s"}}));

    let mut turns = Vec::new();
    for _ in 0..4 {
        let status = chat(&app, &request).await.status();
        turns.push((status, provider.judge_requests().len()));
    }

    assert_eq!(
        turns,
        [
            (StatusCode::OK, 1),
            (StatusCode::OK, 2),
            // The rest is not enough for a judge and the answer.
            (StatusCode::OK, 2),
            (StatusCode::TOO_MANY_REQUESTS, 2),
        ]
    );
    let usage = telemetry.events().await.expect("events should be readable");
    let cost = usage.iter().map(|event| event.estimated_cost).sum::<f64>();
    assert!((cost - 0.0035).abs() < 1e-9, "{cost}");
    let judged = events(&telemetry)
        .await
        .into_iter()
        .filter(|event| event.kind == RoutingEventKind::JudgeInvocation)
        .collect::<Vec<_>>();
    assert_eq!(judged.len(), 2);
    assert_eq!(judged[0].session_id.as_deref(), Some("s"));
    assert_eq!(judged[0].payload["model_id"], "good");
}

#[tokio::test]
async fn explaining_does_not_get_around_the_session_budget() {
    let provider = Provider::choosing("fair").await;
    let telemetry = TelemetryStore::memory();
    let app = build_app(&session_config(&provider), telemetry.clone());
    let request = request(&json!({"max_tokens": 500, "metadata": {"session_id": "s"}}));

    for asked in [1, 2, 3, 3] {
        let response = post_json(&app, "/v1/brouter/route/explain", &request).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(provider.judge_requests().len(), asked);
    }

    assert_eq!(events(&telemetry).await, Vec::new());
    assert_eq!(chat(&app, &request).await.status(), StatusCode::OK);
    let decision = route_decision(&telemetry).await;
    assert_eq!(decision["features"]["is_first_message"], true);
}

#[tokio::test]
async fn a_configured_judge_need_not_be_a_model_for_the_answer() {
    let group = json!({"model": "group:inside"});
    let rule = json!({"rules": [{
        "name": "r", "when_contains": ["zebra"], "require_attributes": {"lane": "x"},
    }]});
    let denied = json!({"default_profile": "p", "profiles": {"p": {
        "deny": [{"models": ["judge"]}],
    }}});
    let not_allowed = json!({"default_profile": "p", "profiles": {"p": {
        "allow": [{"providers": ["first"]}, {"providers": ["second"]}],
    }}});
    let local = json!({"metadata": {"brouter_preference": "local"}});
    for (router, changes, is_asked) in [
        (json!({}), &group, true),
        (rule, &json!({}), true),
        (denied, &group, false),
        (not_allowed, &group, false),
        (json!({}), &local, false),
    ] {
        let judge = Provider::choosing("fair").await;
        let inside = Provider::choosing("good").await;
        let mut base = config(&inside, &inside);
        base["models"]["judge"] = base["models"]["good"].clone();
        base["models"]["judge"]["provider"] = json!("outside");
        for id in ["good", "fair"] {
            base["models"][id]["attributes"] = json!({"lane": "x"});
            base["models"][id]["capabilities"] = json!(["chat", "reasoning", "local"]);
        }
        let mut settings = json!({
            "router": {
                "llm_judge": {"model": "judge"},
                "groups": {"inside": ["good", "fair"]},
            },
            "providers": {"outside": {"base_url": judge.url}},
        });
        merge(&mut settings["router"], &router);

        let route = planned(&parse(base, &settings), &request(changes)).await;

        let context = format!("{router} {changes}");
        assert_eq!(judge.requests().len(), usize::from(is_asked), "{context}");
        assert_eq!(
            inside.judge_requests().len(),
            usize::from(!is_asked),
            "one that may answer takes over: {context}"
        );
        let selected = if is_asked { "fair" } else { "good" };
        assert_eq!(
            route.decision.selected_model.as_str(),
            selected,
            "{context}"
        );
    }
}

#[tokio::test]
async fn the_judge_only_sets_controls_that_the_chosen_model_has() {
    let provider = Provider::start(|_| {
        answer(
            r#"{"selected_model": "good", "service_tier": "priority", "reasoning_effort": "low"}"#,
        )
    })
    .await;
    let plain = config(&provider, &provider);
    let variants = json!({
        "router": {"llm_judge": {"model": "good", "trigger": {"score_gap_threshold": 1000.0}}},
        "providers": {"first": {"controls": {"virtual_variants": {
            "service_tiers": ["standard", "priority"],
        }}}},
    });

    let without = planned(&parse(plain.clone(), &json!({})), &request(&json!({}))).await;
    let with = planned(&parse(plain, &variants), &request(&json!({}))).await;

    assert_eq!(without.decision.request_controls.service_tier, None);
    assert_eq!(
        with.decision.request_controls.service_tier.as_deref(),
        Some("priority")
    );
    assert_eq!(
        with.decision.selected_model.as_str(),
        "good__service_tier_priority"
    );
    for route in [without, with] {
        let controls = &route.decision.request_controls;
        assert_eq!(controls.reasoning_effort.as_deref(), Some("low"));
    }
}

#[tokio::test]
async fn the_judge_does_not_lead_to_a_variant_that_it_was_not_shown() {
    let provider =
        Provider::start(|_| answer(r#"{"selected_model": "fair", "reasoning_effort": "high"}"#))
            .await;
    let config = parse(
        config(&provider, &provider),
        &json!({
            "router": {"llm_judge": {"model": "good", "shortlist": {
                "deny": [{"attributes": {"reasoning_effort": "high"}}],
            }}},
            "providers": {"second": {"controls": {"virtual_variants": {
                "reasoning_efforts": ["high"],
            }}}},
        }),
    );

    let judged = planned(&config, &request(&json!({}))).await.decision;
    let requested = planned(&config, &request(&json!({"reasoning_effort": "high"})))
        .await
        .decision;

    assert_eq!(judged.selected_model.as_str(), "fair");
    assert_eq!(
        judged.request_controls.reasoning_effort.as_deref(),
        Some("high")
    );
    assert_eq!(
        requested.selected_model.as_str(),
        "fair__reasoning_effort_high"
    );
}

#[tokio::test]
async fn an_expired_pool_does_not_count() {
    let provider = Provider::choosing("good").await;
    for (expires_at_ms, selected) in [(1, "good"), (u64::MAX, "fair")] {
        let config = parse(
            config(&provider, &provider),
            &json!({
                "router": {"default_judge": false},
                "providers": {"first": {"resource_pools": [{
                    "id": "credit",
                    "remaining": 0.0,
                    "total": 10.0,
                    "expires_at_ms": expires_at_ms,
                }]}},
            }),
        );

        let route = planned(&config, &request(&json!({}))).await;

        assert_eq!(route.decision.selected_model.as_str(), selected);
        assert_eq!(
            route.decision.request_controls.resource_pools,
            Vec::<String>::new()
        );
    }
}

#[tokio::test]
async fn a_pool_of_the_standard_tier_counts_under_the_name_that_openai_uses() {
    let provider = Provider::choosing("good").await;
    let config = parse(
        config(&provider, &provider),
        &json!({
            "router": {"default_judge": false},
            "providers": {"first": {
                "base_url": "https://api.openai.com/v1",
                "resource_pools": [{
                    "id": "standard",
                    "applies_to": {"attributes": {"service_tier": "standard"}},
                }],
            }},
        }),
    );
    for (tier, sent, pools) in [
        ("standard", "default", vec!["standard"]),
        ("priority", "priority", vec![]),
    ] {
        let route = planned(&config, &request(&json!({"service_tier": tier}))).await;

        let controls = route.decision.request_controls;
        assert_eq!(controls.service_tier.as_deref(), Some(sent));
        assert_eq!(controls.resource_pools, pools, "{tier}");
    }
}

#[tokio::test]
async fn telemetry_and_headers_tell_what_was_sent() {
    let provider = Provider::choosing("good").await;
    let config = parse(
        config(&provider, &provider),
        &json!({
            "router": {"default_judge": false, "aliases": {"nick": "good"}},
            "providers": {
                "first": {"controls": {"omit_request_fields": ["reasoning_effort"]}},
                "second": {"controls": {"attribute_mappings": {"latency_class": {"priority": {
                    "request_fields": {"service_tier": "fast-lane"},
                }}}}},
            },
            "models": {"fair": {"attributes": {"latency_class": "priority"}}},
        }),
    );

    for stream in [false, true] {
        for (model, tier, effort) in [
            ("good", None, None),
            ("fair", Some("fast-lane"), Some("high")),
        ] {
            let telemetry = TelemetryStore::memory();
            let app = build_app(&config, telemetry.clone());
            let request = request(&json!({
                "model": model, "stream": stream, "reasoning_effort": "max",
            }));

            let response = chat(&app, &request).await;

            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(header(&response, "x-brouter-service-tier"), tier);
            assert_eq!(header(&response, "x-brouter-reasoning-effort"), effort);
            body_text(response).await;
            let sent = provider.requests().pop().expect("the request was sent");
            assert_eq!(sent["service_tier"].as_str(), tier);
            assert_eq!(sent["reasoning_effort"].as_str(), effort);
            let usage = telemetry.events().await.expect("events should be readable");
            assert_eq!(usage[0].service_tier.as_deref(), tier);
            assert_eq!(usage[0].reasoning_effort.as_deref(), effort);
            for event in events(&telemetry).await {
                if let Some(controls) = event.payload.get("request_controls") {
                    assert_eq!(controls["service_tier"].as_str(), tier);
                    assert_eq!(controls["reasoning_effort"].as_str(), effort);
                }
            }
        }
    }
}

async fn events(telemetry: &TelemetryStore) -> Vec<RoutingEvent> {
    telemetry
        .routing_events()
        .await
        .expect("events should be readable")
}

/// Returns what was recorded about the only decision.
async fn route_decision(telemetry: &TelemetryStore) -> Value {
    let mut events = events(telemetry).await;
    events.retain(|event| event.kind == RoutingEventKind::RouteDecision);
    assert_eq!(events.len(), 1);
    events.remove(0).payload
}

#[tokio::test]
async fn all_events_of_a_stream_carry_the_id_of_its_request() {
    let provider = Provider::choosing("good").await;
    let config = parse(config(&provider, &provider), &json!({}));
    let telemetry = TelemetryStore::memory();
    let app = build_app(&config, telemetry.clone());

    let mut ids = Vec::new();
    for _ in 0..2 {
        let response = chat(&app, &request(&json!({"stream": true}))).await;
        let id = header(&response, "x-brouter-request-id")
            .expect("each response has an ID")
            .to_string();
        body_text(response).await;
        ids.extend([id.clone(), id.clone(), id.clone(), id]);
    }

    let events = events(&telemetry).await;
    let recorded = events
        .iter()
        .map(|event| event.request_id.clone())
        .collect::<Vec<_>>();
    assert_eq!(
        recorded, ids,
        "a judge, a decision, an attempt and its usage each"
    );
    assert_eq!(events[0].kind, RoutingEventKind::JudgeInvocation);
    assert_eq!(events[3].kind, RoutingEventKind::ProviderAttempt);
    assert_eq!(events[3].payload["total_tokens"], 5);
}

/// Configurations that exercise each part of a decision.
fn varied_configs() -> Vec<Value> {
    let variants = json!({"first": {"controls": {"virtual_variants": {
        "service_tiers": ["standard", "priority"], "reasoning_efforts": ["low", "high"],
    }}}});
    let low_pool = json!({"first": {"resource_pools": [{
        "id": "credit", "remaining": 1.0, "total": 10.0,
    }]}});
    vec![
        json!({}),
        json!({"router": {"default_judge": false}}),
        json!({"router": {"default_objective": "strongest"}}),
        json!({"router": {"default_objective": "cheapest", "scoring": {"cheapest_cost_weight": 5000.0}},
            "models": {"good": {"input_cost_per_million": 9.0}}}),
        json!({"router": {"default_profile": "cheap"}}),
        json!({"router": {"default_profile": "p", "profiles": {"p": {"deny": [
            {"models": ["good"], "reason": "no"}]}}}}),
        json!({"router": {"default_profile": "p", "profiles": {"p": {"deny": [
            {"providers": ["first"], "hard": false, "penalty": 50.0}]}}}}),
        json!({"router": {"default_profile": "p", "profiles": {"p": {
            "context": {"safety_margin_ratio": 3.0}}}}}),
        json!({"router": {"rules": [{"name": "r", "when_contains": ["zebra"],
            "prefer_attributes": {"lane": "x"}, "llm_judge": true}]},
            "models": {"fair": {"attributes": {"lane": "x"}}}}),
        json!({"router": {"llm_judge": {"model": "fair", "shortlist": {"deny": [
            {"models": ["fair"]}]}}}}),
        json!({"router": {"llm_judge": {"model": "fair", "budget": {"max_estimated_cost": 0.0}}}}),
        json!({"router": {"max_estimated_cost": 0.001},
            "models": {"good": {"output_cost_per_million": 900.0}}}),
        json!({"providers": variants}),
        json!({"providers": low_pool, "router": {"dynamic_policy": {
            "disable_attributes_when_low": {"latency_class": "priority", "reasoning_effort": "high"}}}}),
        json!({"providers": variants, "router": {"default_judge": false}}),
        json!({"providers": low_pool, "router": {"aliases": {"nick": "good"},
            "groups": {"all": ["nick", "fair"]}}}),
        json!({"providers": {"first": {"controls": {"omit_request_fields": ["reasoning_effort"]}}}}),
    ]
}

#[tokio::test]
async fn explain_tells_what_the_server_does() {
    let provider = Provider::choosing("fair").await;
    let requests = [
        json!({}),
        json!({"messages": [{"role": "user", "content": "debug this stack trace: ```panic```"}]}),
        json!({"reasoning_effort": "high", "service_tier": "priority"}),
        json!({"metadata": {"brouter_profile": "fast", "session_id": "s"}}),
        json!({"metadata": {"brouter_preference": "cheaper"}}),
        json!({"model": "profile:strong"}),
        json!({"model": "group:all"}),
        json!({"model": "good"}),
    ];
    let mut routes = 0;
    for changes in varied_configs() {
        let mut config = parse(config(&provider, &provider), &changes);
        let all = ["good", "fair"].map(ToString::to_string).to_vec();
        config.router.groups.entry("all".to_string()).or_insert(all);
        for request_changes in &requests {
            let context = format!("{changes} {request_changes}");
            let request = request(request_changes);
            let options = ExplainOptions {
                first_message: true,
                force_judge: false,
            };
            let explained = explain(&config, &request, options).await;
            let telemetry = TelemetryStore::memory();
            let app = build_app_with_api_key_and_introspection(
                &config,
                telemetry.clone(),
                None,
                merge_configured_resource_pools(&config, Vec::new()),
            );
            let over_http = post_json(&app, "/v1/brouter/route/explain", &request).await;
            assert!(events(&telemetry).await.is_empty(), "{context}");
            let response = chat(&app, &request).await;

            let Ok(explained) = explained else {
                assert!(!over_http.status().is_success(), "{context}");
                assert_eq!(response.status(), over_http.status(), "{context}");
                continue;
            };
            let explained_text =
                serde_json::to_string(&explained).expect("a decision should serialize");
            assert_eq!(body_text(over_http).await, explained_text, "{context}");
            let expected = json!(explained);

            assert_eq!(response.status(), StatusCode::OK, "{context}");
            assert_eq!(
                header(&response, "x-brouter-selected-model"),
                Some(explained.selected_model.as_str()),
                "{context}"
            );
            let sent = provider.requests().pop().expect("the request was sent");
            let controls = &explained.request_controls;
            assert_eq!(
                (
                    sent["service_tier"].as_str(),
                    sent["reasoning_effort"].as_str()
                ),
                (
                    controls.service_tier.as_deref(),
                    controls.reasoning_effort.as_deref()
                ),
                "{context}"
            );
            let decision = route_decision(&telemetry).await;
            assert_eq!(decision["reasons"], expected["reasons"], "{context}");
            assert_eq!(
                decision["excluded_candidates"], expected["excluded_candidates"],
                "{context}"
            );
            assert_eq!(
                decision["features"]["is_first_message"], true,
                "explaining does not use up the first message: {context}"
            );
            assert_eq!(
                decision["judge"].is_null(),
                explained.reasoning.is_none(),
                "{context}"
            );
            routes += 1;
        }
    }
    assert!(routes > 100, "only {routes} routes were compared");
}

#[tokio::test]
async fn explain_can_force_the_judge_and_a_later_message() {
    let provider = Provider::choosing("fair").await;
    let config = parse(
        config(&provider, &provider),
        &json!({"models": {"good": {"quality": 99}}}),
    );
    let explain_with = async |first_message, force_judge| {
        let options = ExplainOptions {
            first_message,
            force_judge,
        };
        explain(&config, &request(&json!({})), options)
            .await
            .expect("a model should be selected")
    };

    let plain = explain_with(false, false).await;
    assert!(!plain.features.is_first_message);
    assert_eq!(plain.selected_model.as_str(), "good");
    let forced = explain_with(true, true).await;
    assert!(forced.features.is_first_message);
    assert_eq!(forced.selected_model.as_str(), "fair");
}

/// The upstream model that a configuration picks for a prompt if no provider reports its models.
fn picked(config: &BrouterConfig, prompt: &str) -> String {
    picked_with(config, Vec::new(), prompt)
}

fn picked_with(
    config: &BrouterConfig,
    snapshots: Vec<IntrospectionSnapshot>,
    prompt: &str,
) -> String {
    let request = serde_json::from_value(json!({
        "model": "auto",
        "messages": [{"role": "user", "content": prompt}],
    }))
    .expect("the request is valid");
    let router = build_runtime_routing_state(config, snapshots, None).router;
    let selected = router
        .route_chat(&request, true)
        .expect("a model should fit")
        .selected_model;
    router
        .models()
        .iter()
        .find(|model| model.id == selected)
        .expect("the router knows the model that it selects")
        .upstream_model
        .clone()
}

/// The fallback catalog adds models to a provider, which must not replace a configured one.
#[test]
fn catalog_models_do_not_win_over_a_configured_model() {
    let config = serde_json::from_value::<BrouterConfig>(json!({
        "providers": {"openai": {"base_url": "https://api.openai.com/v1"}},
        "models": {"strong_cloud": {
            "provider": "openai",
            "model": "gpt-4.1",
            "context_window": 128_000,
            "input_cost_per_million": 2.0,
            "output_cost_per_million": 8.0,
            "quality": 90,
            "capabilities": ["chat", "code", "json", "tools"],
        }},
    }))
    .expect("the configuration is valid");
    let models = build_runtime_routing_state(&config, Vec::new(), None).router;
    assert!(models.models().len() > 1, "the catalog adds models");

    let long = "word ".repeat(40_000);
    for prompt in ["Hello there", "Write a Rust function", long.as_str()] {
        assert_eq!(picked(&config, prompt), "gpt-4.1", "{prompt:.40}");
    }
}

/// What a provider reports that lists its models with their capabilities.
fn discovered(provider: &str, models: &[(&str, &[ModelCapability])]) -> IntrospectionSnapshot {
    let models = models.iter().map(|(id, capabilities)| {
        let mut model = CatalogModel {
            upstream_model: (*id).to_string(),
            ..CatalogModel::default()
        };
        model.fields.context_window.value = Some(2_000_000);
        model.fields.capabilities.value = Some(capabilities.to_vec());
        ((*id).to_string(), model)
    });
    IntrospectionSnapshot {
        provider: ProviderId::new(provider),
        fetched_at_ms: 0,
        source: SnapshotSource {
            kind: SnapshotSourceKind::ProviderApi,
            endpoint: None,
            label: None,
        },
        catalog: Some(ModelCatalogSnapshot {
            models: models.collect(),
        }),
        account: None,
        warnings: Vec::new(),
    }
}

const DISCOVERED: &[(&str, &[ModelCapability])] = &[
    (
        "openai/gpt-5-nano",
        &[
            ModelCapability::Chat,
            ModelCapability::Tools,
            ModelCapability::Json,
            ModelCapability::Reasoning,
        ],
    ),
    (
        "some/free-model",
        &[ModelCapability::Chat, ModelCapability::Tools],
    ),
];

#[test]
fn discovered_models_do_not_win_over_a_configured_model() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../brouter.example.toml");
    let mut config = brouter_config::load_config(&path).expect("the example should load");
    config.providers.insert(
        "openrouter".to_string(),
        serde_json::from_value(json!({"base_url": "https://openrouter.ai/api/v1"}))
            .expect("the provider is valid"),
    );
    let picked = |config: &BrouterConfig, prompt: &str| {
        picked_with(config, vec![discovered("openrouter", DISCOVERED)], prompt)
    };

    for objective in ["balanced", "cheapest", "strongest", "fastest"] {
        config.router.default_objective = objective.to_string();
        for prompt in ["Hello there", "Write a Rust function"] {
            let selected = picked(&config, prompt);
            assert!(!selected.contains('/'), "{objective} {prompt}: {selected}");
        }
    }

    // Without a quality of its own the configured model still comes first.
    config.router.default_objective = "balanced".to_string();
    config.models.retain(|id, _| id == "strong_cloud");
    let strong = config.models.get_mut("strong_cloud");
    strong.expect("the example has this model").quality = None;
    assert_eq!(picked(&config, "Write a Rust function"), "claude-opus-5-6");
    // Only what no configured model can do goes to a discovered one.
    config.router.metadata.allow_fallback_catalog = false;
    let strong = config.models.get_mut("strong_cloud");
    strong.expect("the example has this model").capabilities = vec!["chat".to_string()];
    assert_eq!(picked(&config, "Hello there"), "claude-opus-5-6");
    assert_eq!(
        picked(&config, "Write a Rust function"),
        "openai/gpt-5-nano"
    );
}

#[test]
fn a_guessed_capability_only_fills_a_gap() {
    let config = serde_json::from_value::<BrouterConfig>(json!({
        "providers": {
            "openai": {"base_url": "https://api.openai.com/v1"},
            "openrouter": {"base_url": "https://openrouter.ai/api/v1"},
        },
    }))
    .expect("the configuration is valid");
    let snapshot = || vec![discovered("openrouter", DISCOVERED)];
    let code = "Write a Rust function";
    assert_eq!(picked_with(&config, snapshot(), code), "gpt-6-luna");

    let mut only_discovered = config;
    only_discovered.providers.remove("openai");
    let selected = picked_with(&only_discovered, snapshot(), code);
    assert_eq!(selected, "openai/gpt-5-nano");
}

#[tokio::test]
async fn the_judge_does_not_prefer_a_discovered_model() {
    let provider = Provider::choosing("second/gpt-5").await;
    let config = parse(
        config(&provider, &provider),
        &json!({"router": {"llm_judge": {
            "model": "good",
            "trigger": {"score_gap_threshold": 1000.0},
        }}}),
    );
    let snapshots = vec![discovered("second", &[("gpt-5", &[ModelCapability::Chat])])];
    let state = app_state(&config, TelemetryStore::memory(), None, snapshots);

    let route = planned_by(&state, &request(&json!({}))).await;

    let ids = route.decision.candidates.iter();
    let mut ids = ids.map(|candidate| candidate.model_id.as_str());
    assert_eq!(ids.next_back(), Some("second/gpt-5"), "it stays a fallback");
    assert_eq!(route.decision.selected_model.as_str(), "good");
    assert!(route.decision.reasoning.is_some(), "the judge was asked");
}

#[test]
fn a_configured_model_without_a_quality_stays_ahead_of_the_catalog() {
    let config = |models: Value| {
        serde_json::from_value::<BrouterConfig>(json!({
            "providers": {
                "openai": {"base_url": "https://api.openai.com/v1"},
                "ollama": {"base_url": "http://localhost:11434/v1"},
            },
            "models": models,
        }))
        .expect("the configuration is valid")
    };
    let strong = config(json!({"strong": {
        "provider": "openai",
        "model": "gpt-4.1",
        "context_window": 1_000_000,
        "input_cost_per_million": 2.0,
        "output_cost_per_million": 8.0,
        "capabilities": ["chat", "code", "json", "tools"],
    }}));
    let long = "word ".repeat(40_000);
    for prompt in ["Hello there", "Write a Rust function", long.as_str()] {
        assert_eq!(picked(&strong, prompt), "gpt-4.1", "{prompt:.40}");
    }
    let local = config(json!({"thinker": {
        "provider": "ollama",
        "model": "thinker",
        "context_window": 32_768,
        "quality": 10,
        "capabilities": ["chat", "code", "local", "reasoning"],
    }}));
    for prompt in ["Hello there", "Compare the architecture of both"] {
        assert_eq!(picked(&local, prompt), "thinker", "{prompt}");
    }
}

async fn responses_provider() -> Provider {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    let upstream = AxumRouter::new().route(
        "/v1/responses",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            assert!(!headers.contains_key("chatgpt-account-id"));
            assert!(!headers.contains_key("openai-beta"));
            seen.lock().expect("no test panicked").push(body);
            async {
                let call = json!({
                    "type": "response.output_item.done",
                    "output_index": 1,
                    "item": {
                        "type": "function_call", "name": "lookup",
                        "call_id": "call_1", "arguments": "{}",
                    },
                });
                let end = json!({
                    "type": "response.completed",
                    "response": {"status": "completed", "usage": {
                        "input_tokens": 11, "output_tokens": 5,
                        "input_tokens_details": {"cached_tokens": 7},
                        "output_tokens_details": {"reasoning_tokens": 2},
                    }},
                });
                (
                    [("content-type", "text/event-stream")],
                    format!("data: {call}\n\ndata: {end}\n\n"),
                )
            }
        }),
    );
    Provider::serve(upstream, requests).await
}

#[tokio::test]
async fn openai_fallback_round_trips_tools_through_responses() {
    let provider = responses_provider().await;
    let config = parse(
        json!({
            "router": {"default_judge": false},
            "providers": {"openai": {"base_url": provider.url, "wire_api": "responses"}},
        }),
        &json!({}),
    );
    let app = build_app(&config, TelemetryStore::memory());
    for stream in [false, true] {
        let body = request(&json!({
            "stream": stream,
            "reasoning_effort": "high",
            "max_completion_tokens": 500,
            "messages": [{"role": "user", "content": [
                {"type": "image_url", "image_url": {"url": "https://example.org/a.png"}}
            ]}],
            "tools": [{"type": "function", "function": {
                "name": "lookup", "parameters": {"type": "object"}
            }}],
            "response_format": {
                "type": "json_schema",
                "json_schema": {"name": "result", "schema": {"type": "object"}}
            }
        }));
        let response = chat(&app, &body).await;
        assert_eq!(response.status(), StatusCode::OK);
        let text = body_text(response).await;
        let chunks: Vec<Value> = if stream {
            assert!(text.trim_end().ends_with("data: [DONE]"));
            text.lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .filter(|data| *data != "[DONE]")
                .map(|data| serde_json::from_str(data).expect("valid chunk"))
                .collect()
        } else {
            vec![serde_json::from_str(&text).expect("valid completion")]
        };
        let field = if stream { "delta" } else { "message" };
        let calls: Vec<_> = chunks
            .iter()
            .filter_map(|chunk| chunk["choices"][0][field]["tool_calls"].as_array())
            .flatten()
            .collect();
        assert_eq!(calls[0]["id"], "call_1");
        assert_eq!(calls[0]["function"]["name"], "lookup");
        assert_eq!(
            calls
                .iter()
                .filter_map(|call| call["function"]["arguments"].as_str())
                .collect::<String>(),
            "{}"
        );
        assert!(
            chunks
                .iter()
                .any(|chunk| chunk["choices"][0]["finish_reason"] == "tool_calls")
        );
        let usage = &chunks.last().expect("usage")["usage"];
        assert_eq!(usage["total_tokens"], 16);
        assert_eq!(usage["prompt_tokens_details"]["cached_tokens"], 7);
        assert_eq!(usage["completion_tokens_details"]["reasoning_tokens"], 2);
    }
    assert_eq!(provider.requests().len(), 2);
    for body in provider.requests() {
        assert_eq!(body["model"], "gpt-6-luna");
        assert_eq!(body["stream"], true);
        assert_eq!(body["max_output_tokens"], 500);
        assert_eq!(body["tools"][0]["name"], "lookup");
        assert_eq!(body["tools"][0]["strict"], false);
        assert_eq!(body["reasoning"]["effort"], "high");
        assert_eq!(body["text"]["format"]["name"], "result");
        assert_eq!(
            body["input"][0]["content"][0]["image_url"],
            "https://example.org/a.png"
        );
    }
}

#[test]
fn openai_without_configured_models_answers_every_kind_of_prompt() {
    let config = serde_json::from_value::<BrouterConfig>(json!({
        "providers": {"openai": {"base_url": "https://api.openai.com/v1"}},
    }))
    .expect("the configuration is valid");

    for (prompt, model) in [
        ("Hello there", "gpt-6-luna"),
        ("Write a Rust function", "gpt-6-luna"),
        ("Compare the architecture of both", "gpt-6-luna"),
        ("Why is this complex?", "gpt-6-luna"),
    ] {
        assert_eq!(picked(&config, prompt), model, "{prompt}");
    }
}

#[test]
fn the_example_config_sends_code_to_its_strong_model() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../brouter.example.toml");
    let config = brouter_config::load_config(&path).expect("the example should load");

    for prompt in ["Hello there", "Write a Rust function"] {
        assert_eq!(picked(&config, prompt), "claude-opus-5-6", "{prompt}");
    }
}

/// The rule of the README, a cloud model that is ahead of two local ones, and a
/// conversation whose first message matches the rule.
fn private_conversation(cloud: &Provider, local: &Provider) -> (BrouterConfig, Value) {
    let mut base = config(cloud, local);
    base["models"]["good"]["quality"] = json!(90);
    base["models"]["fair"]["capabilities"] = json!(["chat", "reasoning", "local"]);
    base["models"]["spare"] = base["models"]["fair"].clone();
    base["models"]["spare"]["provider"] = json!("third");
    base["models"]["spare"]["quality"] = json!(10);
    let settings = json!({
        "router": {
            "default_judge": false,
            "llm_judge": {"model": "good", "trigger": {"score_gap_threshold": 1000.0}},
            "rules": [{
                "name": "private-local",
                "when_contains": ["secret"],
                "objective": "local_only",
                "require_capabilities": ["local"],
            }],
        },
        "providers": {"third": {"base_url": local.url}},
    });
    let messages = json!([
        {"role": "user", "content": "my secret is 42"},
        {"role": "assistant", "content": "noted"},
        {"role": "user", "content": "hello there, zebra"},
    ]);
    (parse(base, &settings), messages)
}

#[tokio::test]
async fn a_private_conversation_stays_local_and_its_route_says_why() {
    let cloud = Provider::choosing("good").await;
    let local = Provider::choosing("fair").await;
    let (config, messages) = private_conversation(&cloud, &local);
    let telemetry = TelemetryStore::memory();
    let app = build_app(&config, telemetry.clone());
    let follow_up = request(&json!({"messages": messages}));

    let explained = post_json(&app, "/v1/brouter/route/explain", &follow_up).await;
    let explained: Value =
        serde_json::from_str(&body_text(explained).await).expect("decision should be JSON");
    let response = chat(&app, &follow_up).await;

    assert_eq!(header(&response, "x-brouter-selected-model"), Some("fair"));
    assert_eq!(cloud.requests(), Vec::<Value>::new(), "nor does it judge");
    let matched = json!([{"rule": "private-local", "index": 0, "role": "user"}]);
    assert_eq!(explained["features"]["matched_messages"], matched);
    let recorded = route_decision(&telemetry).await;
    assert_eq!(recorded["features"]["matched_messages"], matched);
    assert!(!recorded.to_string().contains("secret is 42"));

    let other = chat(&app, &request(&json!({}))).await;
    assert_eq!(header(&other, "x-brouter-selected-model"), Some("good"));
}

#[tokio::test]
async fn a_private_session_stays_local_without_the_words() {
    let cloud = Provider::choosing("good").await;
    let local = Provider::choosing("fair").await;
    let (config, messages) = private_conversation(&cloud, &local);
    let telemetry = TelemetryStore::memory();
    let ask = async |app: &AxumRouter, session: &str, messages: Option<&Value>| {
        let mut changes = json!({"metadata": {"session_id": session}});
        if let Some(messages) = messages {
            changes["messages"] = messages.clone();
        }
        let response = chat(app, &request(&changes)).await;
        header(&response, "x-brouter-selected-model").map(ToOwned::to_owned)
    };
    let (good, fair) = (Some("good".to_string()), Some("fair".to_string()));

    let app = build_app(&config, telemetry.clone());
    assert_eq!(ask(&app, "a", None).await, good, "nothing has matched yet");
    assert_eq!(ask(&app, "a", Some(&messages)).await, fair);
    assert_eq!(ask(&app, "a", None).await, fair);
    assert_eq!(ask(&app, "b", None).await, good, "another session");

    let restarted = build_app(&config, telemetry);
    let summary = request(&json!({"metadata": {"session_id": "a"}}));
    let explained = post_json(&restarted, "/v1/brouter/route/explain", &summary).await;
    let explained: Value =
        serde_json::from_str(&body_text(explained).await).expect("decision should be JSON");
    assert_eq!(
        explained["features"]["session_rules"],
        json!(["private-local"])
    );
    assert_eq!(ask(&restarted, "a", None).await, fair);
    assert_eq!(ask(&restarted, "b", None).await, good);
}

#[tokio::test]
async fn a_fallback_of_a_private_conversation_stays_local() {
    let cloud = Provider::choosing("good").await;
    for stream in [false, true] {
        let failing = AxumRouter::new().route(
            "/v1/chat/completions",
            post(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "{}") }),
        );
        let failing = Provider::serve(failing, Arc::default()).await;
        let local = Provider::choosing("fair").await;
        let (mut config, messages) = private_conversation(&cloud, &failing);
        let changes = json!({"messages": messages, "stream": stream});

        let response = chat(
            &build_app(&config, TelemetryStore::memory()),
            &request(&changes),
        )
        .await;
        assert!(response.status().is_server_error());

        config
            .providers
            .get_mut("third")
            .expect("the provider is configured")
            .base_url = Some(local.url.clone());
        let response = chat(
            &build_app(&config, TelemetryStore::memory()),
            &request(&changes),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(header(&response, "x-brouter-selected-model"), Some("spare"));
        assert_eq!(header(&response, "x-brouter-fallback-used"), Some("true"));
    }
    assert_eq!(cloud.requests(), Vec::<Value>::new());
}
