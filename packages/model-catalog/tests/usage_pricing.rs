//! Regression tests for caller-supplied usage valuations.

use bcode_model_catalog::{ModelCatalog, price_session_usage};
use bcode_session_models::{SessionCostEstimate, SessionTokenUsage};

fn openai_api_key_target() -> bcode_model_catalog_models::ModelSupportTarget {
    bcode_model_catalog_models::ModelSupportTarget {
        provider: "openai".to_owned(),
        auth_mode: "api_key".to_owned(),
        api_surface: "responses_api".to_owned(),
        integration: Some("bcode".to_owned()),
    }
}

/// Price 1,000 output, cached, and cache-write tokens at each side of the 272K boundary.
fn assert_tier_pricing(catalog: &ModelCatalog, id: &str, tier: &str, standard: u64, long: u64) {
    for (input, expected) in [(272_000, standard), (272_001, long)] {
        let usage: SessionTokenUsage = serde_json::from_value(serde_json::json!({
            "catalog_provider_id":"openai", "catalog_entry_id":id,
            "pricing_target":openai_api_key_target(),
            "input_tokens":input, "output_tokens":1_000, "total_tokens":input + 1_000,
            "cached_input_tokens":1_000, "cache_write_input_tokens":1_000,
            "pricing_context":{"service_tier":tier,"invocation_class":"ondemand","request_input_tokens":input}
        }))
        .unwrap();
        assert!(
            matches!(
                price_session_usage(catalog, &usage),
                SessionCostEstimate::Estimated { total_micros, .. } if total_micros == expected
            ),
            "{id} {tier} input={input}: {:?}",
            price_session_usage(catalog, &usage)
        );
    }
}

#[test]
fn gpt_6_2_catalog_metadata_and_tier_pricing() {
    let catalog = ModelCatalog::load_bundled().unwrap();
    let models =
        catalog.provider_models_for_support_target("openai", &openai_api_key_target(), false);
    for id in ["gpt-6.2-astra", "gpt-6.2-sol"] {
        let entry = catalog.model("openai", id).unwrap();
        assert_eq!(entry.model_id, id);
        assert_eq!(entry.context_window, Some(1_050_000));
        assert_eq!(entry.max_output_tokens, Some(128_000));
        assert!(entry.capabilities.tool_use);
        assert!(entry.capabilities.image_input);
        assert!(
            !entry
                .reasoning
                .as_ref()
                .unwrap()
                .effort_values
                .contains("none")
        );
        assert!(models.iter().any(|model| model.model_id == id));
    }
    // Ultrafast carries OpenAI's promotional 3x Standard rate for the GPT-6.2 models.
    for (id, tier, standard, long) in [
        ("gpt-6.2-astra", "standard", 2_210_400, 4_400_816),
        ("gpt-6.2-astra", "priority", 4_420_800, 8_801_632),
        ("gpt-6.2-astra", "ultrafast", 6_631_200, 13_202_448),
        ("gpt-6.2-sol", "standard", 552_600, 1_100_204),
        ("gpt-6.2-sol", "priority", 1_105_200, 2_200_408),
        ("gpt-6.2-sol", "ultrafast", 1_657_800, 3_300_612),
    ] {
        assert_tier_pricing(&catalog, id, tier, standard, long);
    }
}

#[test]
fn gpt_6_3_astra_catalog_metadata_and_tier_pricing() {
    let catalog = ModelCatalog::load_bundled().unwrap();
    let models =
        catalog.provider_models_for_support_target("openai", &openai_api_key_target(), false);
    let entry = catalog.model("openai", "gpt-6.3-astra").unwrap();
    assert_eq!(entry.model_id, "gpt-6.3-astra");
    assert_eq!(entry.family.as_deref(), Some("gpt-6"));
    assert_eq!(entry.context_window, Some(1_050_000));
    assert_eq!(entry.max_output_tokens, Some(128_000));
    assert!(entry.capabilities.tool_use);
    assert!(entry.capabilities.image_input);
    assert!(
        !entry
            .reasoning
            .as_ref()
            .unwrap()
            .effort_values
            .contains("none")
    );
    assert!(models.iter().any(|model| model.model_id == "gpt-6.3-astra"));
    for (tier, standard, long) in [
        ("standard", 2_210_400, 4_400_816),
        ("priority", 4_420_800, 8_801_632),
    ] {
        assert_tier_pricing(&catalog, "gpt-6.3-astra", tier, standard, long);
    }
}

#[test]
fn gpt_6_3_astra_has_no_ultrafast_tariff() {
    let catalog = ModelCatalog::load_bundled().unwrap();
    let usage: SessionTokenUsage = serde_json::from_value(serde_json::json!({
        "catalog_provider_id":"openai", "catalog_entry_id":"gpt-6.3-astra",
        "pricing_target":openai_api_key_target(),
        "input_tokens":1_000, "output_tokens":1_000, "total_tokens":2_000,
        "pricing_context":{"service_tier":"ultrafast","invocation_class":"ondemand","request_input_tokens":1_000}
    }))
    .unwrap();
    let estimate = price_session_usage(&catalog, &usage);
    assert!(
        matches!(estimate, SessionCostEstimate::Unavailable { .. }),
        "{estimate:?}"
    );
}

#[test]
fn earlier_ultrafast_models_bill_six_times_standard() {
    let catalog = ModelCatalog::load_bundled().unwrap();
    assert_tier_pricing(&catalog, "gpt-6-astra", "ultrafast", 16_581_000, 33_012_120);
    assert_tier_pricing(&catalog, "gpt-6.1-sol", "ultrafast", 3_315_600, 6_601_224);
}

#[test]
fn gpt_6_1_sol_catalog_metadata_and_pricing() {
    let catalog = ModelCatalog::load_bundled().unwrap();
    let entry = catalog.model("openai", "gpt-6.1-sol").unwrap();
    assert_eq!(entry.model_id, "gpt-6.1-sol");
    assert_eq!(entry.context_window, Some(1_050_000));
    assert_eq!(entry.max_output_tokens, Some(128_000));
    assert!(entry.capabilities.tool_use);
    assert_eq!(
        entry.reasoning.as_ref().unwrap().effort_values,
        ["low", "medium", "high", "xhigh", "max"]
            .into_iter()
            .map(str::to_owned)
            .collect()
    );
    let target = bcode_model_catalog_models::ModelSupportTarget {
        provider: "openai".to_owned(),
        auth_mode: "api_key".to_owned(),
        api_surface: "responses_api".to_owned(),
        integration: Some("bcode".to_owned()),
    };
    assert!(
        catalog
            .provider_models_for_support_target("openai", &target, false)
            .iter()
            .any(|model| model.model_id == "gpt-6.1-sol")
    );
    for (input, expected) in [(272_000, 552_600), (272_001, 1_100_204)] {
        let usage: SessionTokenUsage = serde_json::from_value(serde_json::json!({
            "catalog_provider_id":"openai", "catalog_entry_id":"gpt-6.1-sol",
            "pricing_target":target,
            "input_tokens":input, "output_tokens":1_000, "total_tokens":input + 1_000,
            "cached_input_tokens":1_000, "cache_write_input_tokens":1_000,
            "pricing_context":{"service_tier":"standard","invocation_class":"ondemand","request_input_tokens":input}
        })).unwrap();
        assert!(
            matches!(price_session_usage(&catalog, &usage), SessionCostEstimate::Estimated { total_micros, .. } if total_micros == expected),
            "input={input}: {:?}",
            price_session_usage(&catalog, &usage)
        );
    }
}

#[test]
fn sol_and_luna_catalog_metadata_and_pricing() {
    let catalog = ModelCatalog::load_bundled().unwrap();
    let target = bcode_model_catalog_models::ModelSupportTarget {
        provider: "openai".to_owned(),
        auth_mode: "api_key".to_owned(),
        api_surface: "responses_api".to_owned(),
        integration: Some("bcode".to_owned()),
    };
    let models = catalog.provider_models_for_support_target("openai", &target, false);
    let fallback = catalog.fallback_model_ids_for_support_target("openai", &target);
    for (id, standard, long) in [
        ("gpt-6-sol", 552_700, 1_100_404),
        ("gpt-6-luna", 27_635, 55_020),
    ] {
        let entry = catalog.model("openai", id).unwrap();
        assert_eq!(entry.model_id, id);
        assert_eq!(
            catalog
                .model("openai", &format!("{id}-snapshot"))
                .unwrap()
                .model_id,
            id
        );
        assert_eq!(entry.family.as_deref(), Some("gpt-6"));
        assert!(entry.capabilities.image_input);
        assert!(entry.capabilities.tool_use);
        assert!(entry.capabilities.structured_outputs);
        assert!(entry.capabilities.prompt_cache);
        let reasoning = entry.reasoning.as_ref().unwrap();
        assert_eq!(
            reasoning.effort_values,
            ["none", "low", "medium", "high", "xhigh", "max"]
                .into_iter()
                .map(str::to_owned)
                .collect()
        );
        assert_eq!(reasoning.default_effort.as_deref(), Some("medium"));
        let model = models.iter().find(|model| model.model_id == id).unwrap();
        assert_eq!(model.context_window, Some(1_050_000));
        assert_eq!(model.max_output_tokens, Some(128_000));
        assert!(fallback.iter().any(|model| model == id));
        for (input, expected) in [(272_000, standard), (272_001, long)] {
            let usage: SessionTokenUsage = serde_json::from_value(serde_json::json!({
                "catalog_provider_id":"openai", "catalog_entry_id":id,
                "pricing_target":target,
                "input_tokens":input, "output_tokens":1_000, "total_tokens":input + 1_000,
                "cached_input_tokens":1_000, "cache_write_input_tokens":1_000,
                "pricing_context":{"service_tier":"standard","invocation_class":"ondemand","request_input_tokens":input}
            })).unwrap();
            assert!(
                matches!(
                    price_session_usage(&catalog, &usage),
                    SessionCostEstimate::Estimated { total_micros, .. } if total_micros == expected
                ),
                "{id} input={input}: {:?}",
                price_session_usage(&catalog, &usage)
            );
        }
    }
    assert_eq!(
        catalog.model("openai", "gpt-6").unwrap().model_id,
        "gpt-6-astra"
    );
    for id in ["gpt-5.6-sol", "gpt-5.6-luna"] {
        assert_eq!(catalog.model("openai", id).unwrap().model_id, id);
    }
}

#[test]
fn astra_session_requires_the_reported_cache_write_bucket() {
    let catalog = ModelCatalog::load_bundled().unwrap();
    let mut usage: SessionTokenUsage = serde_json::from_value(serde_json::json!({
        "catalog_provider_id":"openai","catalog_entry_id":"gpt-6-astra",
        "pricing_target":{"provider":"openai","auth_mode":"chatgpt_subscription","api_surface":"chatgpt_codex","integration":"bcode"},
        "input_tokens":11331,"output_tokens":13,"total_tokens":11344,"cached_input_tokens":0,
        "pricing_context":{"service_tier":"standard","invocation_class":"ondemand","billing_scope":"in_region","request_input_tokens":11331}
    })).unwrap();
    assert_eq!(
        price_session_usage(&catalog, &usage),
        SessionCostEstimate::Unavailable {
            reason: bcode_session_models::SessionCostUnavailableReason::ProviderUsageIncomplete,
        }
    );
    for (written, expected) in [(0, 113_960), (11_331, 142_287)] {
        usage.cache_write_input_tokens = Some(written);
        let cost = price_session_usage(&catalog, &usage);
        assert!(
            matches!(cost, SessionCostEstimate::Estimated { total_micros, .. } if total_micros == expected)
        );
    }
    usage.cached_input_tokens = Some(10_000);
    usage.cache_write_input_tokens = Some(1_000);
    assert!(matches!(
        price_session_usage(&catalog, &usage),
        SessionCostEstimate::Estimated {
            total_micros: 26_460,
            ..
        }
    ));
    usage.cache_write_input_tokens = Some(2_000);
    assert_eq!(
        price_session_usage(&catalog, &usage),
        SessionCostEstimate::Unavailable {
            reason: bcode_session_models::SessionCostUnavailableReason::ConflictingUsage,
        }
    );
}

#[test]
fn subscription_estimate_discounts_cached_input_at_both_context_tiers() {
    let catalog = ModelCatalog::load_bundled().unwrap();
    for (input, cached, output, expected_micros) in [
        (192_259, 191_744, 657, 229_744),
        (523_364, 522_880, 3_352, 1_306_840),
    ] {
        let usage: SessionTokenUsage = serde_json::from_value(serde_json::json!({
            "catalog_provider_id": "openai", "catalog_entry_id": "gpt-6-astra",
            "pricing_target": {"provider":"openai", "auth_mode":"chatgpt_subscription",
                "api_surface":"chatgpt_codex", "integration":"bcode"},
            "input_tokens": input, "cached_input_tokens": cached,
            "cache_write_input_tokens": 0, "output_tokens": output,
            "pricing_context": {"service_tier":"standard", "invocation_class":"ondemand",
                "billing_scope":"in_region", "request_input_tokens":input, "cache_ttl_seconds":86400}
        })).unwrap();
        let SessionCostEstimate::Estimated {
            currency,
            total_micros,
            components,
            ..
        } = price_session_usage(&catalog, &usage)
        else {
            panic!("recorded normalized usage must have an estimate");
        };
        assert_eq!(currency, "USD");
        assert_eq!(total_micros, expected_micros);
        assert_eq!(
            components.iter().map(|part| part.cost_micros).sum::<u64>(),
            total_micros
        );
        assert_eq!(
            components
                .iter()
                .find(|part| part.bucket == "input")
                .unwrap()
                .tokens,
            input - cached
        );
        assert_eq!(
            components
                .iter()
                .find(|part| part.bucket == "cache_read_input")
                .unwrap()
                .tokens,
            cached
        );
    }
}

#[test]
fn supplied_snapshot_prices_recorded_model_not_embedded_cost() {
    let mut document = ModelCatalog::load_bundled().unwrap().document().clone();
    let entry = document
        .providers
        .get_mut("openai")
        .unwrap()
        .models
        .get_mut("gpt-6-astra")
        .unwrap();
    entry.deployments.clear();
    entry.pricing = Some(
        serde_json::from_value(serde_json::json!({
            "currency":"USD", "unit":"per_million_tokens", "input_micros":1_000_000,
            "cached_input_micros":100_000,"output_micros":2_000_000,"revision":"supplied"
        }))
        .unwrap(),
    );
    let usage: SessionTokenUsage = serde_json::from_value(serde_json::json!({
        "request_id":"attempt","observation_id":"attempt:usage","terminal":true,
        "request":{"provider_plugin_id":"bcode.openai-compatible","effective_model_id":"gpt-6-astra",
          "request_id":"attempt","model_turn_id":"turn","round":0,"request_fingerprint":"f","context_epoch":0},
        "catalog_provider_id":"openai","catalog_entry_id":"gpt-6-astra",
        "input_tokens":100,"cached_input_tokens":90,"output_tokens":10,
        "cost":{"status":"estimated","currency":"USD","total_micros":9999,"source":"old"}
    })).unwrap();
    let before = serde_json::to_vec(&usage).unwrap();
    let cost = price_session_usage(&ModelCatalog::new(document.clone()), &usage);
    assert!(
        matches!(cost, SessionCostEstimate::Estimated { total_micros:39, revision: Some(ref revision), .. } if revision == "supplied")
    );
    document.providers.clear();
    assert!(matches!(
        price_session_usage(&ModelCatalog::new(document), &usage),
        SessionCostEstimate::Unavailable { .. }
    ));
    assert_eq!(serde_json::to_vec(&usage).unwrap(), before);
}
