//! The runtime plugins through the `workflow-runtime/v1` contract: what they describe,
//! and what a script reports when its runtime plugin is disabled.

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use bcode_plugin_sdk::{
    ConcurrentRustPlugin, NativeServiceContext, PluginConfigContext, ServiceBridge,
    ServiceCancellation, ServiceEventEmitter, ServiceRequest, TransientProgressLimits,
};
use bcode_workflow::catalog::{DiscoveryRequest, discover};
use bcode_workflow::models::contract::{RuntimeDescription, runtime};

const RUNTIME_INTERFACE_ID: &str = runtime::INTERFACE_ID_STR;
use bcode_workflow::models::{
    DiscoveryRoot, Readiness, RootKind, Submission, TaskOutcome, Timestamp,
};
use bcode_workflow::plugin::{
    ContributionOptions, PluginCall, PluginCallError, PluginServices, RUNTIME_DISABLED,
};
use bcode_workflow::script::conformance::test_limits;
use bcode_workflow::{
    CelEvaluator, Engine, EngineConfig, ManualClock, MemoryStorage, TaskRegistry, TriggerKinds,
    collect_contributions,
};
use bcode_workflow_js_plugin::JsRuntimePlugin;
use bcode_workflow_lua_plugin::LuaRuntimePlugin;
use serde_json::{Value, json};

/// The runtime plugins as a host's plugin runtime presents them: providers come from their
/// manifests, and calls go through their native service entry points as encoded bytes.
#[derive(Debug)]
struct Runtimes {
    enabled: BTreeSet<String>,
}

fn provides_runtime(manifest: &str) -> bool {
    let manifest: toml::Value = toml::from_str(manifest).expect("manifest");
    manifest["services"]
        .as_array()
        .expect("services")
        .iter()
        .any(|service| service["interface_id"].as_str() == Some(RUNTIME_INTERFACE_ID))
}

#[async_trait]
impl PluginServices for Runtimes {
    fn providers(&self, interface_id: &str) -> Vec<String> {
        let manifests = [
            (
                bcode_workflow_js_plugin::PLUGIN_ID,
                include_str!("../bcode-plugin.toml"),
            ),
            (
                bcode_workflow_lua_plugin::PLUGIN_ID,
                include_str!("../../workflow-lua-plugin/bcode-plugin.toml"),
            ),
        ];
        manifests
            .into_iter()
            .filter(|(id, manifest)| {
                interface_id == RUNTIME_INTERFACE_ID
                    && provides_runtime(manifest)
                    && self.enabled.contains(*id)
            })
            .map(|(id, _)| id.to_owned())
            .collect()
    }

    async fn call(&self, call: PluginCall) -> Result<Value, PluginCallError> {
        if ![
            bcode_workflow_js_plugin::PLUGIN_ID,
            bcode_workflow_lua_plugin::PLUGIN_ID,
        ]
        .contains(&call.plugin_id.as_str())
        {
            return Err(PluginCallError::Unavailable(call.plugin_id));
        }
        bcode_workflow::testing::bridge_contract_call(&call, |payload| {
            let context = NativeServiceContext {
                plugin_id: call.plugin_id.clone(),
                request: ServiceRequest {
                    interface_id: call.interface_id.clone(),
                    operation: call.operation.clone(),
                    payload,
                },
                config: PluginConfigContext::default(),
                events: ServiceEventEmitter::default(),
                cancellation: ServiceCancellation::default(),
                bridge: ServiceBridge::default(),
                transient_progress_limits: TransientProgressLimits::default(),
            };
            let response = if call.plugin_id == bcode_workflow_js_plugin::PLUGIN_ID {
                JsRuntimePlugin.invoke_service_concurrent(context)
            } else {
                LuaRuntimePlugin.invoke_service_concurrent(context)
            };
            match response.error {
                None => Ok(response.payload),
                Some(error) => Err(PluginCallError::Service {
                    code: error.code,
                    message: error.message,
                }),
            }
        })
    }
}

fn services(enabled: &[&str]) -> Arc<dyn PluginServices> {
    Arc::new(Runtimes {
        enabled: enabled.iter().map(|id| (*id).to_owned()).collect(),
    })
}

#[tokio::test]
async fn each_runtime_plugin_describes_its_language() {
    let services = services(&[
        bcode_workflow_js_plugin::PLUGIN_ID,
        bcode_workflow_lua_plugin::PLUGIN_ID,
    ]);
    for (plugin, language, extensions) in [
        (
            bcode_workflow_js_plugin::PLUGIN_ID,
            "js",
            vec!["js", "mjs", "ts"],
        ),
        (bcode_workflow_lua_plugin::PLUGIN_ID, "lua", vec!["lua"]),
    ] {
        let response = services
            .call(PluginCall {
                plugin_id: plugin.into(),
                interface_id: RUNTIME_INTERFACE_ID.into(),
                operation: "describe".into(),
                payload: Value::Null,
                timeout: std::time::Duration::from_secs(1),
            })
            .await
            .expect("describe");
        let description: RuntimeDescription = serde_json::from_value(response).expect("decode");
        assert_eq!(description.language, language);
        assert_eq!(description.extensions, extensions);
        assert_eq!(description.contract_version, 1);
    }
    let unsupported = services
        .call(PluginCall {
            plugin_id: bcode_workflow_js_plugin::PLUGIN_ID.into(),
            interface_id: RUNTIME_INTERFACE_ID.into(),
            operation: "run".into(),
            payload: json!({}),
            timeout: std::time::Duration::from_secs(1),
        })
        .await;
    assert!(matches!(unsupported, Err(PluginCallError::Service { .. })));
}

#[tokio::test]
async fn a_script_whose_runtime_plugin_is_disabled_says_so() {
    let linked = [
        bcode_workflow_js_plugin::linked_runtime(),
        bcode_workflow_lua_plugin::linked_runtime(),
    ];
    let contributions = collect_contributions(
        &services(&[bcode_workflow_lua_plugin::PLUGIN_ID]),
        &linked,
        TaskRegistry::with_builtins(),
        TriggerKinds::with_builtins(),
        ContributionOptions {
            script_limits: test_limits(),
            ..ContributionOptions::default()
        },
    )
    .await;
    assert_eq!(contributions.diagnostics, Vec::new());

    let root = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        root.path().join("hello.workflow.ts"),
        "export default async function () { return 1; }\n",
    )
    .expect("write js");
    std::fs::write(
        root.path().join("greet.workflow.lua"),
        "return { main = function() return \"hi\" end }\n",
    )
    .expect("write lua");
    let catalog = discover(
        &DiscoveryRequest {
            roots: vec![DiscoveryRoot {
                path: root.path().to_string_lossy().into_owned(),
                kind: RootKind::Repository,
                tier: 0,
            }],
            scripts: contributions.runtimes.clone(),
            script_limits: test_limits(),
            ..DiscoveryRequest::default()
        },
        &CelEvaluator::default(),
    );
    let hello = catalog
        .entries
        .iter()
        .find(|entry| entry.name == "hello")
        .expect("the TypeScript file is still listed");
    assert_eq!(hello.readiness, Readiness::Invalid);
    let diagnostic = hello
        .diagnostics
        .iter()
        .find(|diagnostic| diagnostic.code == RUNTIME_DISABLED)
        .unwrap_or_else(|| panic!("{:#?}", hello.diagnostics));
    assert!(
        diagnostic.message.contains("bcode.workflow-js is disabled"),
        "{}",
        diagnostic.message
    );
    let greet = catalog.runnable("greet").expect("the Lua script runs");

    let engine = Engine::builder(Arc::new(MemoryStorage::new()), EngineConfig::new("t"))
        .clock(Arc::new(ManualClock::new(Timestamp(1_000))))
        .registry(contributions.registry)
        .build();
    let run = engine
        .submit(Submission::new(
            greet.workflow().expect("definition"),
            json!(null),
        ))
        .await
        .expect("submit")
        .run;
    engine.run_until_idle().await.expect("run");
    let outcome = engine
        .reader()
        .task(&run.id, run.root_task)
        .await
        .expect("read")
        .expect("root")
        .terminal_outcome()
        .cloned();
    assert_eq!(
        outcome,
        Some(TaskOutcome::Completed {
            result: json!("hi")
        })
    );
}
