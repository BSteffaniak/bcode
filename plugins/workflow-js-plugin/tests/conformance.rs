//! The engine's script conformance suite, in JavaScript and in TypeScript.

use std::sync::Arc;

use bcode_workflow::script::ScriptRuntime;
use bcode_workflow::script::conformance::{Fixtures, Scenario};

struct JavaScript;

impl Fixtures for JavaScript {
    fn runtime(&self) -> Arc<dyn ScriptRuntime> {
        bcode_workflow_js_plugin::runtime()
    }

    fn extension(&self) -> &'static str {
        "js"
    }

    fn source(&self, scenario: Scenario) -> Option<String> {
        let source = match scenario {
            Scenario::Sequential => include_str!("scenarios/sequential.js"),
            Scenario::FanOutAll => include_str!("scenarios/fan_out_all.js"),
            Scenario::AllFailsFast => include_str!("scenarios/all_fails_fast.js"),
            Scenario::Any => include_str!("scenarios/any.js"),
            Scenario::AllSettled => include_str!("scenarios/all_settled.js"),
            Scenario::Keys => include_str!("scenarios/keys.js"),
            Scenario::Reordered => include_str!("scenarios/reordered.js"),
            Scenario::ReorderedExplicit => include_str!("scenarios/reordered_explicit.js"),
            Scenario::WaitAndSleep => include_str!("scenarios/wait_and_sleep.js"),
            Scenario::Context => include_str!("scenarios/context.js"),
            Scenario::MapFunction => include_str!("scenarios/map_function.js"),
            Scenario::MapSpec => include_str!("scenarios/map_spec.js"),
            Scenario::Call => include_str!("scenarios/call.js"),
            Scenario::RerunLimit => include_str!("scenarios/rerun_limit.js"),
            Scenario::Thrown => include_str!("scenarios/thrown.js"),
            Scenario::TimeLimit => include_str!("scenarios/time_limit.js"),
            Scenario::MemoryLimit => include_str!("scenarios/memory_limit.js"),
            Scenario::SwallowedTimeLimit => include_str!("scenarios/swallowed_time_limit.js"),
            Scenario::SwallowedMemoryLimit => {
                include_str!("scenarios/swallowed_memory_limit.js")
            }
            Scenario::ImitatedLimit => include_str!("scenarios/imitated_limit.js"),
            Scenario::ModuleTimeLimit => include_str!("scenarios/module_time_limit.js"),
            Scenario::ModuleMemoryLimit => include_str!("scenarios/module_memory_limit.js"),
            Scenario::ModuleLargeExport => include_str!("scenarios/module_large_export.js"),
            Scenario::ConcurrentBranches => include_str!("scenarios/concurrent_branches.js"),
            Scenario::Sandbox => include_str!("scenarios/sandbox.js"),
            Scenario::Stalled => include_str!("scenarios/stalled.js"),
            Scenario::Outline => include_str!("scenarios/outline.js"),
            Scenario::StaticDefinition => include_str!("scenarios/static_definition.js"),
        };
        Some(source.to_owned())
    }
}

bcode_workflow::script_conformance_tests!(JavaScript);

/// The scenarios that exercise TypeScript, with types stripped before they run.
mod typescript {
    use super::{Arc, Fixtures, Scenario, ScriptRuntime};

    pub struct TypeScript;

    impl Fixtures for TypeScript {
        fn runtime(&self) -> Arc<dyn ScriptRuntime> {
            bcode_workflow_js_plugin::runtime()
        }

        fn extension(&self) -> &'static str {
            "ts"
        }

        fn source(&self, scenario: Scenario) -> Option<String> {
            let source = match scenario {
                Scenario::Sequential => include_str!("scenarios/ts/sequential.ts"),
                Scenario::FanOutAll => include_str!("scenarios/ts/fan_out_all.ts"),
                Scenario::Outline => include_str!("scenarios/ts/outline.ts"),
                _ => return None,
            };
            Some(source.to_owned())
        }
    }

    bcode_workflow::script_conformance_tests!(TypeScript);
}
