//! The host's requests beside a turn and the Bedrock plugin together: caching that is off.

use super::bedrock_thinking::{bedrock_state, simulated_service};
use super::*;
use serde_json::json;

/// The model caches on its own, and bills the writes, unless a request selects explicit mode.
#[tokio::test(flavor = "multi_thread")]
async fn a_summary_opts_out_of_the_caching_that_mantle_does_by_itself() {
    let (address, service) = simulated_service(vec![Vec::new()]);
    let sessions = SessionManager::default();
    let session_id = sessions
        .create_session(None, test_working_directory())
        .await
        .expect("create session")
        .id;
    let mut state = bedrock_state(sessions);
    state.startup_config.model.prompt_cache.mode = bcode_model::PromptCacheMode::Off;
    let target = resolve_model_request_target(
        &state,
        ModelRequestTargetInput {
            session_id: None,
            provider_plugin_id: Some("bcode.bedrock"),
            selected_model_id: Some("openai.gpt-5.6-sol"),
            provider_context: &bcode_model::ProviderRequestContext {
                settings: BTreeMap::from([
                    ("transport".to_string(), "mantle_openai".to_string()),
                    ("mantle_base_url".to_string(), format!("http://{address}")),
                    ("region".to_string(), "us-east-1".to_string()),
                ]),
                env: BTreeMap::from([(
                    "AWS_BEARER_TOKEN_BEDROCK".to_string(),
                    "test-token".to_string(),
                )]),
                ..bcode_model::ProviderRequestContext::default()
            },
            native_default: false,
        },
    )
    .await
    .expect("request target");
    // The service answers with an empty stream; only the request that it received matters.
    let _ = auxiliary_generation::generate_resolved(
        &state,
        auxiliary_generation::ResolvedRequest {
            session_id,
            provider_plugin_id: "bcode.bedrock".to_string(),
            target,
            system_prompt: "Summarize.".to_string(),
            prompt: "The user asked for a summary.".to_string(),
            structured_output: None,
            max_input_tokens: 4_000,
            max_output_tokens: 300,
            timeout_ms: 20_000,
        },
        bcode_plugin_sdk::ServiceCancellation::default(),
    )
    .await;

    let bodies = service.join().expect("service ends");
    assert_eq!(bodies[0]["model"], "openai.gpt-5.6-sol");
    assert_eq!(
        bodies[0]["prompt_cache_options"],
        json!({"mode": "explicit"})
    );
    let body = bodies[0].to_string();
    for mark in ["prompt_cache_breakpoint", "prompt_cache_key"] {
        assert!(!body.contains(mark), "{body}");
    }
    drop(state);
}
