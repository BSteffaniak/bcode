//! Loading behavior specific to the JavaScript runtime.

use bcode_workflow::script::{ScriptLimits, ScriptSource};

fn load(name: &str, text: &str) -> Result<bcode_workflow::script::ScriptModule, Vec<String>> {
    bcode_workflow_js_plugin::runtime()
        .load(&ScriptSource::new(name, text), &ScriptLimits::default())
        .map_err(|diagnostics| {
            diagnostics
                .into_iter()
                .map(|diagnostic| diagnostic.code)
                .collect()
        })
}

#[test]
fn static_imports_have_no_loader() {
    let codes = load(
        "import.workflow.js",
        include_str!("scenarios/static_import.js"),
    )
    .expect_err("an import cannot load");
    assert_eq!(codes, ["module_error"]);
}

#[test]
fn syntax_errors_are_diagnostics() {
    let codes = load("broken.workflow.js", "export default async function (wf) {")
        .expect_err("a syntax error");
    assert_eq!(codes, ["syntax_error"]);
}

#[test]
fn typescript_that_needs_code_generation_is_rejected() {
    let codes = load(
        "enum.workflow.ts",
        "enum Color { Red }\nexport default async function () { return Color.Red; }\n",
    )
    .expect_err("enums need code generation");
    assert_eq!(codes, ["unsupported_syntax"]);
}

#[test]
fn module_scope_has_no_wf_calls() {
    let codes = load(
        "eager.workflow.js",
        "wf.step(\"conformance.echo\", 1);\nexport default async function () {}\n",
    )
    .expect_err("module scope cannot spawn");
    assert_eq!(codes, ["module_error"]);
}

#[test]
fn a_file_without_entry_or_definition_is_not_runnable() {
    let module = load("empty.workflow.js", "export const x = 1;\n").expect("loads");
    assert!(!module.exports.runnable);
    assert!(module.exports.workflow.is_none());
}

#[test]
fn meta_exports_schemas() {
    let module = load(
        "meta.workflow.js",
        "export const meta = { description: \"d\", input: { type: \"object\" } };\nexport \
         default async function () {}\n",
    )
    .expect("loads");
    assert_eq!(module.exports.meta.description.as_deref(), Some("d"));
    assert!(module.exports.meta.input.is_some());
}

#[test]
fn the_declaration_file_ships() {
    assert!(bcode_workflow_js_plugin::WF_TYPES.contains("export interface Wf"));
}
