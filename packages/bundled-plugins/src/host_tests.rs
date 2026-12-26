//! Bundled plugins called through the host, as the daemon calls them.

fn load(enabled: &[&str]) -> bcode_plugin::PluginHost {
    let selection = if enabled.is_empty() {
        bcode_plugin::PluginSelection::all_enabled()
    } else {
        bcode_plugin::PluginSelection {
            mode: bcode_plugin::PluginSelectionMode::Explicit,
            enabled: enabled.iter().map(|id| (*id).to_owned()).collect(),
            disabled: std::collections::BTreeSet::new(),
        }
    };
    let bundles = super::static_bundled_plugins();
    let selected = bcode_plugin::filter_selected_static_registrations(&bundles, &selection)
        .expect("bundled selection");
    super::test_host::load_selected(&selected).expect("bundled plugins activate")
}

/// Services still on the product plugin runtime, which leaves unknown operations to the plugin.
/// The harnesses answer them with their typed rejection. An entry goes when its plugin is ported.
const UNPORTED: &[(&str, &str)] = &[
    ("bcode.antigravity-harness", "harness-tool-queue/v1"),
    ("bcode.codex-harness", "harness-tool-queue/v1"),
    ("bcode.feedback", "prompt-contribution/v1"),
];

/// A frame of another contract, and an operation no contract declares, are refused by every
/// service of every bundled plugin before its handler runs.
#[test]
fn every_bundled_service_refuses_foreign_frames_and_unknown_operations() {
    let mut host = load(&[]);
    let foreign = bmux_plugin_sdk::service_contract::encode("other/v1", &[7; 32], b"{}")
        .expect("foreign frame");
    let mut accepted = Vec::new();
    for plugin in host.loaded_plugins() {
        for service in &plugin.manifest().services {
            let served = (plugin.manifest().id.as_str(), service.interface_id.as_str());
            if UNPORTED.contains(&served) {
                continue;
            }
            for (operation, payload) in [
                ("no_such_operation", Vec::new()),
                ("no_such_operation", foreign.clone()),
            ] {
                let answer =
                    plugin.invoke_service(service.interface_id.clone(), operation, payload);
                if answer.is_ok_and(|response| response.error.is_none()) {
                    accepted.push(format!("{} {}", plugin.manifest().id, service.interface_id));
                }
            }
        }
    }
    host.deactivate_all().expect("deactivate");
    assert!(accepted.is_empty(), "{accepted:?}");
}

/// A declared operation refuses a frame it cannot decode, whether the frame or its body is bad.
#[cfg(all(
    feature = "static-bundled-code-review-plugin",
    feature = "static-bundled-fake-provider-plugin"
))]
#[test]
fn declared_operations_refuse_undecodable_requests() {
    use bcode_code_review_models::code_review_contract as review;
    use bcode_model::contract as model;
    let mut host = load(&["bcode.fake-provider", "bcode.code_review"]);
    for (plugin_id, interface_id, contract, operation) in [
        (
            "bcode.fake-provider",
            model::INTERFACE_ID_STR,
            model::SERVICE_CONTRACT,
            model::OP_CAPABILITIES.as_str(),
        ),
        (
            "bcode.code_review",
            review::INTERFACE_ID_STR,
            review::SERVICE_CONTRACT,
            review::OP_SOURCES_RESOLVE.as_str(),
        ),
    ] {
        let plugin = host
            .loaded_plugins()
            .iter()
            .find(|plugin| plugin.manifest().id == plugin_id)
            .expect("loaded plugin");
        let invoke = |payload| plugin.invoke_service(interface_id, operation, payload);
        let frame = |interface_id, contract| {
            bmux_plugin_sdk::service_contract::encode(interface_id, contract, b"not a request")
                .expect("frame")
        };
        assert!(
            invoke(frame(interface_id, &[7; 32])).is_err(),
            "{plugin_id}: a frame of another contract version"
        );
        let refused = invoke(frame(interface_id, contract)).expect("bad body is answered");
        assert_eq!(
            refused.error.expect("refused").code,
            "invalid_request",
            "{plugin_id}"
        );
    }
    host.deactivate_all().expect("deactivate");
}

/// A harness operation reaches its plugin, which asks the host for its settings before it acts,
/// and one addressed to another plugin is refused.
#[cfg(feature = "static-bundled-claude-code-plugin")]
#[test]
fn a_harness_operation_is_served_through_the_host() {
    use bcode_harness_models as harness;
    let request = |plugin_id: &str| harness::HarnessRequest {
        schema_version: harness::HARNESS_SCHEMA_VERSION,
        request_id: "inspect".into(),
        instance: harness::HarnessInstance {
            instance_id: "unconfigured".into(),
            plugin_id: plugin_id.into(),
            executable: "/nonexistent/claude".into(),
            config_namespace: "/nonexistent/config".into(),
            auth: harness::HarnessAuthBinding {
                provider_id: "claude-code".into(),
                profile: "native".into(),
                credential_namespace: "/nonexistent/config".into(),
                custody: harness::HarnessAuthCustody::NativeManaged,
            },
        },
        kind: harness::HarnessRequestKind::Inspect,
    };
    let mut host = load(&["bcode.claude-code"]);
    let inspect = |plugin_id| {
        host.loaded_plugins()[0]
            .invoke_service(
                harness::contract::INTERFACE_ID_STR,
                "inspect",
                harness::encode_harness_request(&request(plugin_id)).expect("request"),
            )
            .expect("answered")
    };
    // Admitted, then refused on the settings it asked the host for: this host has none.
    let answer = inspect("bcode.claude-code");
    assert_eq!(answer.error.expect("refused").code, "invalid_config");
    let foreign = inspect("bcode.other");
    assert_eq!(foreign.error.expect("refused").code, "invalid_request");
    host.deactivate_all().expect("deactivate");
}

#[cfg(any(
    feature = "static-bundled-fake-provider-plugin",
    feature = "static-bundled-auth-broker-provider-plugin",
    feature = "static-bundled-bedrock-provider-plugin"
))]
mod provider_diagnostics {
    use bcode_xray::{XRAY_SCHEMA_VERSION, XrayCorrelation, XrayHub, XrayObserveRequest};

    const SESSION: &str = "00000000-0000-0000-0000-000000000000";

    /// Serve one observed turn through the host and return what the provider recorded as
    /// `domain`, by event name, with every event's data, and whether it then deactivated.
    fn observed_turn(
        plugin_id: &str,
        domain: &str,
        request: &serde_json::Value,
    ) -> (Vec<(String, String)>, bool) {
        let hub = XrayHub::default();
        let mut observation = hub
            .observe(XrayObserveRequest {
                schema_version: XRAY_SCHEMA_VERSION,
                session_id: SESSION.into(),
                deep_capture: true,
            })
            .expect("observation");
        let capture = hub.context(XrayCorrelation {
            session_id: SESSION.into(),
            turn_id: Some("observed-turn".into()),
            ..Default::default()
        });
        let request = serde_json::from_value(request.clone()).expect("turn request");
        let payload = bcode_model::run_turn_payload(&request).expect("payload");
        let mut host = super::load(&[plugin_id]);
        let answer = capture.scope_sync(|| {
            host.loaded_plugins()[0].invoke_service_with_events(
                bcode_model::contract::INTERFACE_ID_STR,
                bcode_model::contract::OP_RUN_TURN.as_str(),
                payload,
                |_| {},
            )
        });
        drop(answer);
        let deactivated = host.deactivate_all().is_ok();
        observation.finalize().expect("finalize");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let mut recorded = Vec::new();
            while let Some(envelope) = observation.recv().await {
                if envelope.event.domain == domain {
                    assert_eq!(
                        envelope.event.correlation.turn_id.as_deref(),
                        Some("observed-turn")
                    );
                    recorded.push((
                        envelope.event.name.clone(),
                        serde_json::to_string(&envelope.event.data).expect("event data"),
                    ));
                }
            }
            (recorded, deactivated)
        })
    }

    fn assert_recorded(recorded: &[(String, String)], expected: &[&str], secret: &str) {
        for name in expected {
            assert!(
                recorded.iter().any(|(recorded, _)| recorded == name),
                "{name} missing from {recorded:?}"
            );
        }
        assert!(
            recorded.iter().all(|(_, data)| !data.contains(secret)),
            "a capture holds the credential"
        );
    }

    #[cfg(feature = "static-bundled-fake-provider-plugin")]
    #[test]
    fn an_observed_fake_turn_is_recorded_through_the_host() {
        let (recorded, deactivated) = observed_turn(
            "bcode.fake-provider",
            "provider.fake",
            &serde_json::json!({
                "session_id": SESSION, "turn_id": "observed-turn", "model_id": "fake-echo",
                "messages": [{"role": "user", "content": [{"type": "text", "text": "hello"}]}],
                "provider_context": {"settings": {"api_key": "never-captured"}}
            }),
        );
        assert_recorded(
            &recorded,
            &["adapted_request", "stream_record", "normalized_outcome"],
            "never-captured",
        );
        assert!(deactivated);
    }

    /// A loopback port nothing listens on, because it was just released.
    #[cfg(any(
        feature = "static-bundled-auth-broker-provider-plugin",
        feature = "static-bundled-bedrock-provider-plugin",
        feature = "static-bundled-openai-compatible-provider-plugin"
    ))]
    fn unused_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .expect("unused port")
            .port()
    }

    #[cfg(feature = "static-bundled-bedrock-provider-plugin")]
    #[test]
    fn an_observed_bedrock_turn_is_recorded_through_the_host() {
        let (recorded, deactivated) = observed_turn(
            "bcode.bedrock",
            "provider.bedrock",
            &serde_json::json!({
                "session_id": SESSION, "turn_id": "observed-turn",
                "model_id": "openai.gpt-unreachable",
                "messages": [{"role": "user", "content": [{"type": "text", "text": "hello"}]}],
                "provider_context": {
                    "api_surface": "responses",
                    "settings": {"mantle_base_url": format!("http://127.0.0.1:{}", unused_port())},
                    "auth": {"credentials": {"bearer_token": {"value": "never-captured"}}}
                }
            }),
        );
        assert_recorded(
            &recorded,
            &["adapted_request", "normalized_outcome"],
            "never-captured",
        );
        assert!(deactivated);
    }

    #[cfg(feature = "static-bundled-openai-compatible-provider-plugin")]
    #[test]
    fn an_observed_openai_compatible_turn_is_recorded_through_the_host() {
        let (recorded, deactivated) = observed_turn(
            "bcode.openai-compatible",
            "provider.openai_compatible",
            &serde_json::json!({
                "session_id": SESSION, "turn_id": "observed-turn", "model_id": "unreachable",
                "messages": [{"role": "user", "content": [{"type": "text", "text": "hello"}]}],
                "provider_context": {
                    "settings": {"base_url": format!("http://127.0.0.1:{}/v1", unused_port())},
                    "auth": {"credentials": {"api_key": {"value": "never-captured"}}}
                }
            }),
        );
        assert_recorded(
            &recorded,
            &["adapted_request", "normalized_outcome"],
            "never-captured",
        );
        assert!(deactivated);
    }

    #[cfg(feature = "static-bundled-auth-broker-provider-plugin")]
    #[test]
    fn an_observed_broker_turn_is_recorded_through_the_host() {
        let (recorded, deactivated) = observed_turn(
            "bcode.auth-broker-provider",
            "provider.auth_broker",
            &serde_json::json!({
                "session_id": SESSION, "turn_id": "observed-turn", "model_id": "broker-scoped",
                "messages": [{"role": "user", "content": [{"type": "text", "text": "hello"}]}],
                "provider_context": {
                    "settings": {"broker_url": format!("https://127.0.0.1:{}", unused_port())},
                    "env": {
                        "BCODE_AUTH_BROKER_TOKEN": "never-captured",
                        "BCODE_AUTH_BROKER_EXPIRES_AT": "4102444800"
                    }
                }
            }),
        );
        assert_recorded(
            &recorded,
            &["adapted_request", "operation_outcome"],
            "never-captured",
        );
        // Whether the broker started the turn is unknown, so the plugin refuses to go.
        assert!(!deactivated);
    }
}
