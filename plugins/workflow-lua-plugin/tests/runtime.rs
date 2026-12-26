//! Loading behavior specific to the Lua runtime.

use bcode_workflow::script::{ScriptLimits, ScriptModule, ScriptSource};

fn load(name: &str, text: &str) -> Result<ScriptModule, Vec<String>> {
    bcode_workflow_lua_plugin::runtime()
        .load(&ScriptSource::new(name, text), &ScriptLimits::default())
        .map_err(|diagnostics| {
            diagnostics
                .into_iter()
                .map(|diagnostic| diagnostic.code)
                .collect()
        })
}

#[test]
fn syntax_errors_are_diagnostics() {
    let codes = load("broken.workflow.lua", "return function(wf)").expect_err("a syntax error");
    assert_eq!(codes, ["syntax_error"]);
}

#[test]
fn binary_chunks_are_refused() {
    let codes = load("binary.workflow.lua", "\x1bLua").expect_err("bytecode");
    assert_eq!(codes, ["syntax_error"]);
}

#[test]
fn module_scope_has_no_wf_calls() {
    let codes = load(
        "eager.workflow.lua",
        "wf.step(\"conformance.echo\", 1)\nreturn function() end\n",
    )
    .expect_err("module scope cannot spawn");
    assert_eq!(codes, ["module_error"]);
}

#[test]
fn a_global_main_is_an_entry_point() {
    let module = load("global.workflow.lua", "function main(wf) return 1 end\n").expect("loads");
    assert!(module.exports.runnable);
}

#[test]
fn a_chunk_without_entry_or_definition_is_not_runnable() {
    let module = load("empty.workflow.lua", "return { x = 1 }\n").expect("loads");
    assert!(!module.exports.runnable);
    assert!(module.exports.workflow.is_none());
}

#[test]
fn a_chunk_returning_a_scalar_is_refused() {
    let codes = load("scalar.workflow.lua", "return 1\n").expect_err("not a module");
    assert_eq!(codes, ["module_error"]);
}

#[test]
fn meta_exports_schemas() {
    let module = load(
        "meta.workflow.lua",
        "return { meta = { description = \"d\", input = { type = \"object\" } }, main = \
         function() end }\n",
    )
    .expect("loads");
    assert_eq!(module.exports.meta.description.as_deref(), Some("d"));
    assert!(module.exports.meta.input.is_some());
}

#[test]
fn the_stack_limit_bounds_the_call_depth() {
    let nested = "local function depth(n)\n  if n == 0 then return 0 end\n  return 1 + depth(n - 1)\n\
                  end\ndepth(3000)\nreturn function() end\n";
    let load = |max_stack_bytes| {
        bcode_workflow_lua_plugin::runtime().load(
            &ScriptSource::new("nested.workflow.lua", nested),
            &ScriptLimits {
                max_stack_bytes,
                ..ScriptLimits::default()
            },
        )
    };
    load(ScriptLimits::default().max_stack_bytes).expect("within the default limit");
    let diagnostics = load(64 * 1024).expect_err("past the limit");
    assert_eq!(diagnostics[0].code, "module_error");
    assert!(
        diagnostics[0].message.contains("stack overflow"),
        "{diagnostics:?}"
    );
}
