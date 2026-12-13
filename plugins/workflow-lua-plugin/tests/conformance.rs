//! The engine's script conformance suite, in Lua.

use std::sync::Arc;

use bcode_workflow::script::ScriptRuntime;
use bcode_workflow::script::conformance::{Fixtures, Scenario};

struct Lua;

impl Fixtures for Lua {
    fn runtime(&self) -> Arc<dyn ScriptRuntime> {
        bcode_workflow_lua_plugin::runtime()
    }

    fn extension(&self) -> &'static str {
        "lua"
    }

    fn source(&self, scenario: Scenario) -> Option<String> {
        let source = match scenario {
            Scenario::Sequential => include_str!("scenarios/sequential.lua"),
            Scenario::FanOutAll => include_str!("scenarios/fan_out_all.lua"),
            Scenario::AllFailsFast => include_str!("scenarios/all_fails_fast.lua"),
            Scenario::Any => include_str!("scenarios/any.lua"),
            Scenario::AllSettled => include_str!("scenarios/all_settled.lua"),
            Scenario::Keys => include_str!("scenarios/keys.lua"),
            Scenario::Reordered => include_str!("scenarios/reordered.lua"),
            Scenario::ReorderedExplicit => include_str!("scenarios/reordered_explicit.lua"),
            Scenario::WaitAndSleep => include_str!("scenarios/wait_and_sleep.lua"),
            Scenario::Context => include_str!("scenarios/context.lua"),
            Scenario::MapFunction => include_str!("scenarios/map_function.lua"),
            Scenario::MapSpec => include_str!("scenarios/map_spec.lua"),
            Scenario::Call => include_str!("scenarios/call.lua"),
            Scenario::RerunLimit => include_str!("scenarios/rerun_limit.lua"),
            Scenario::Thrown => include_str!("scenarios/thrown.lua"),
            Scenario::TimeLimit => include_str!("scenarios/time_limit.lua"),
            Scenario::MemoryLimit => include_str!("scenarios/memory_limit.lua"),
            Scenario::SwallowedTimeLimit => include_str!("scenarios/swallowed_time_limit.lua"),
            Scenario::SwallowedMemoryLimit => {
                include_str!("scenarios/swallowed_memory_limit.lua")
            }
            Scenario::ImitatedLimit => include_str!("scenarios/imitated_limit.lua"),
            Scenario::ModuleTimeLimit => include_str!("scenarios/module_time_limit.lua"),
            Scenario::ModuleMemoryLimit => include_str!("scenarios/module_memory_limit.lua"),
            Scenario::ModuleLargeExport => include_str!("scenarios/module_large_export.lua"),
            // Lua scripts have no concurrent branches: an await runs to completion or suspends.
            Scenario::ConcurrentBranches => return None,
            Scenario::Sandbox => include_str!("scenarios/sandbox.lua"),
            Scenario::Outline => include_str!("scenarios/outline.lua"),
            Scenario::StaticDefinition => include_str!("scenarios/static_definition.lua"),
            // A Lua script cannot await anything but a wf handle.
            Scenario::Stalled => return None,
        };
        Some(source.to_owned())
    }
}

bcode_workflow::script_conformance_tests!(Lua);
