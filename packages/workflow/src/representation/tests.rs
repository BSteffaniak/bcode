use bcode_workflow_models::{SourceLocation, StepKind};
use proptest::prelude::*;
use serde_json::{Value, json};

use super::*;
use crate::expr::CelEvaluator;

const TOML: &str = r#"
name = "review"
version = "1.2.0"
description = "Review changed files"

[input]
type = "object"
required = ["files"]
properties = { files = { type = "array", items = { type = "string" } } }

[policy]
retry = 2
priority = 5
pool = "reviews"
limits = { max_concurrency = 4 }

[[steps]]
key = "diff"
kind = "shell.exec"
input = "{'paths': input.files}"
timeout = "2m"
config = { command = "git diff" }

[[steps]]
key = "workers"
kind = "map"
needs = "diff"
over = "input.files"
join = "all_settled"
concurrency = 3

[steps.body]
steps = [
  { key = "inspect", kind = "agent", prompt = "Review the file", response = "text", input = "item" },
]

[[steps]]
key = "gate"
kind = "wait"
needs = ["workers"]
signal = "approval"
schema = { type = "object", properties = { approved = { type = "boolean" } } }
when = true

[[steps]]
key = "pause"
kind = "sleep"
needs = "gate"
duration = "30s"
"#;

const YAML: &str = r#"
name: review
version: "1.2.0"
description: Review changed files
input:
  type: object
  required: [files]
  properties:
    files:
      type: array
      items: {type: string}
policy:
  retry: {max_attempts: 2}
  priority: 5
  pool: reviews
  limits: {max_concurrency: 4}
steps:
  - key: diff
    kind: plugin
    plugin: shell
    op: exec
    version: 1
    input: "{'paths': input.files}"
    timeout_ms: 120000
    config: {command: git diff}
  - key: workers
    kind: map
    needs: [diff]
    over: input.files
    join: all_settled
    concurrency: 3
    body:
      block:
        steps:
          - key: inspect
            kind: agent
            prompt: Review the file
            input: item
  - key: gate
    kind: wait
    needs: workers
    signal: approval
    when: "true"
    schema:
      type: object
      properties:
        approved: {type: boolean}
  - key: pause
    kind: sleep
    needs: [gate]
    duration_ms: 30000
"#;

fn json_text() -> String {
    json!({
        "name": "review",
        "version": "1.2.0",
        "description": "Review changed files",
        "input": {
            "type": "object",
            "required": ["files"],
            "properties": {"files": {"type": "array", "items": {"type": "string"}}}
        },
        "policy": {"retry": 2, "priority": 5, "pool": "reviews", "limits": {"max_concurrency": 4}},
        "steps": [
            {"key": "diff", "kind": "shell.exec@1", "input": "{'paths': input.files}",
             "timeout": 120_000, "config": {"command": "git diff"}},
            {"key": "workers", "kind": "map", "needs": "diff", "over": "input.files",
             "concurrency": 3,
             "body": {"steps": [{"key": "inspect", "kind": "agent", "prompt": "Review the file",
                                 "input": "item"}]}},
            {"key": "gate", "kind": "wait", "needs": ["workers"], "signal": "approval",
             "when": true,
             "schema": {"type": "object", "properties": {"approved": {"type": "boolean"}}}},
            {"key": "pause", "kind": "sleep", "needs": "gate", "duration": "30s"}
        ]
    })
    .to_string()
}

fn parsed(text: &str, format: Format) -> Document {
    let document = parse(text, format).unwrap_or_else(|errors| panic!("{format}: {errors:?}"));
    assert!(
        document.diagnostics.is_empty(),
        "{format}: {:?}",
        document.diagnostics
    );
    document
}

#[test]
fn every_format_reads_the_same_definition() {
    let toml = parsed(TOML, Format::Toml);
    let yaml = parsed(YAML, Format::Yaml);
    let json = parsed(&json_text(), Format::Json);
    assert_eq!(toml.workflow, yaml.workflow);
    assert_eq!(toml.workflow, json.workflow);
    assert_eq!(toml.hash(), yaml.hash());
    assert_eq!(toml.hash(), json.hash());
    assert!(
        toml.validate(&CelEvaluator::default()).is_empty(),
        "{:?}",
        toml.validate(&CelEvaluator::default())
    );
    let StepKind::Plugin(plugin) = &toml.workflow.steps[0].kind else {
        panic!("shorthand kind lowers to a plugin step");
    };
    assert_eq!(plugin.task_kind(), "shell.exec");
    assert_eq!(toml.workflow.steps[0].timeout_ms, Some(120_000));
}

#[test]
fn conversion_between_formats_is_lossless() {
    let original = parsed(TOML, Format::Toml);
    for from in Format::ALL {
        let text = to_string(&original.workflow, from).expect("write");
        let first = parsed(&text, from);
        assert_eq!(first.workflow, original.workflow, "{from}");
        for to in Format::ALL {
            let converted = to_string(&first.workflow, to).expect("write");
            let second = parsed(&converted, to);
            assert_eq!(second.workflow, original.workflow, "{from} -> {to}");
            assert_eq!(second.hash(), original.hash(), "{from} -> {to}");
        }
    }
}

#[test]
fn toml_cannot_hold_null() {
    let mut workflow = parsed(TOML, Format::Toml).workflow;
    workflow.input = Some(bcode_workflow_models::Schema(json!({"default": null})));
    assert!(to_string(&workflow, Format::Toml).is_err());
    assert!(to_string(&workflow, Format::Yaml).is_ok());
}

#[test]
fn syntax_errors_carry_positions() {
    let errors = parse("name = \"x\"\nsteps = [\n", Format::Toml).expect_err("toml");
    assert_eq!(errors[0].code, "syntax_error");
    assert!(errors[0].location.is_some());
    let errors = parse("name: x\nsteps: [\n", Format::Yaml).expect_err("yaml");
    assert!(errors[0].location.is_some());
    let errors = parse("{\n  \"name\": }", Format::Json).expect_err("json");
    assert_eq!(errors[0].location, Some(SourceLocation::new(2, 11)));
}

#[test]
fn shape_errors_name_the_field_and_position() {
    let text = "name = \"x\"\n\n[[steps]]\nkey = \"a\"\nkind = \"sleep\"\nduration_ms = \"soon\"\n";
    let errors = parse(text, Format::Toml).expect_err("shape");
    assert_eq!(errors[0].code, "invalid_field");
    assert_eq!(errors[0].field.as_deref(), Some("steps[0]"));
    assert!(errors[0].message.contains("soon"), "{}", errors[0].message);
    assert!(errors[0].location.is_some());
    let errors = parse(
        "name = \"x\"\n[[steps]]\nkey = \"a\"\nkind = \"sleep\"\ntimeout = \"5 weeks\"\n",
        Format::Toml,
    )
    .expect("an unreadable shorthand leaves the rest of the definition readable")
    .diagnostics;
    assert_eq!(errors[0].code, "invalid_duration");
    assert_eq!(errors[0].location, Some(SourceLocation::new(5, 1)));
}

#[test]
fn unknown_fields_are_errors_with_positions() {
    let text =
        "name = \"x\"\n[[steps]]\nkey = \"a\"\nkind = \"sleep\"\nduration_ms = 5\nneed = \"b\"\n";
    let document = parse(text, Format::Toml).expect("parses");
    assert_eq!(document.diagnostics.len(), 1);
    let unknown = &document.diagnostics[0];
    assert_eq!(unknown.code, "unknown_field");
    assert_eq!(unknown.field.as_deref(), Some("steps[0].need"));
    assert_eq!(unknown.location, Some(SourceLocation::new(6, 1)));
    let quiet = parse(
        "name = \"x\"\n[policy]\npriority = 0\n[[steps]]\nkey = \"a\"\nkind = \"sleep\"\nduration_ms = 5\nneeds = []\n",
        Format::Toml,
    )
    .expect("parses");
    assert!(quiet.diagnostics.is_empty(), "{:?}", quiet.diagnostics);
}

#[test]
fn validation_findings_point_at_the_step() {
    let text = "name = \"x\"\n\n[[steps]]\nkey = \"a\"\nkind = \"sleep\"\nduration_ms = 5\nneeds = \"missing\"\n";
    let document = parse(text, Format::Toml).expect("parses");
    let findings = document.validate(&CelEvaluator::default());
    assert_eq!(findings[0].code, "unknown_need");
    assert_eq!(findings[0].step.as_deref(), Some("a"));
    assert_eq!(findings[0].location, Some(SourceLocation::new(7, 1)));
}

#[test]
fn reads_package_manifests() {
    let manifest = parse_manifest(
        "name = \"git\"\nversion = \"0.1.0\"\nmembers = [\"sync.workflow.toml\"]\n[exports]\nsync = \"sync.workflow.toml\"\n",
        Format::Toml,
    )
    .expect("manifest");
    assert_eq!(manifest.exports["sync"], "sync.workflow.toml");
    let errors = parse_manifest("name: git\n", Format::Yaml).expect_err("missing version");
    assert_eq!(errors[0].code, "invalid_field");
}

#[test]
fn refuses_oversized_and_deep_documents() {
    let deep = format!("{}{}", "[".repeat(100), "]".repeat(100));
    assert!(parse(&deep, Format::Json).is_err());
    let nested = (0..80).fold(json!(1), |inner, _| json!({ "x": inner }));
    let errors = parse_value(json!({"name": "x", "steps": [], "description": nested}))
        .expect_err("too deep");
    assert_eq!(errors[0].code, "too_deep");
    let large = format!("name = \"{}\"", "x".repeat(MAX_SOURCE_BYTES));
    assert_eq!(
        parse(&large, Format::Toml).expect_err("too large")[0].code,
        "source_too_large"
    );
}

fn arbitrary_json() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(|n| json!(n)),
        "[a-z_.@ ]{0,12}".prop_map(Value::String),
        prop::sample::select(vec![
            "steps",
            "key",
            "kind",
            "needs",
            "when",
            "body",
            "map",
            "loop",
            "wait",
            "sleep",
            "call",
            "agent",
            "plugin",
            "shell.exec",
            "input.x",
            "steps.a.output",
            "1 +",
            "item",
            "schema",
            "over",
            "signal",
            "max",
            "until",
        ])
        .prop_map(|text| Value::String(text.to_owned())),
    ];
    leaf.prop_recursive(6, 64, 8, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..6).prop_map(Value::Array),
            prop::collection::btree_map(
                prop::sample::select(vec![
                    "name",
                    "steps",
                    "key",
                    "kind",
                    "needs",
                    "when",
                    "input",
                    "body",
                    "over",
                    "until",
                    "max",
                    "signal",
                    "schema",
                    "duration",
                    "timeout",
                    "retry",
                    "output",
                    "output_from",
                    "policy",
                    "params",
                    "workflow",
                    "hash",
                    "prompt",
                    "block",
                    "step",
                    "concurrency",
                    "join",
                    "type",
                    "config",
                    "plugin",
                    "op",
                    "version",
                    "triggers",
                    "response",
                ]),
                inner,
                0..8,
            )
            .prop_map(|entries| {
                Value::Object(
                    entries
                        .into_iter()
                        .map(|(key, value)| (key.to_owned(), value))
                        .collect(),
                )
            }),
        ]
    })
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    #[test]
    fn random_documents_never_panic(tree in arbitrary_json()) {
        let evaluator = CelEvaluator::default();
        if let Ok(document) = parse_value(tree.clone()) {
            let _ = document.validate(&evaluator);
            for format in Format::ALL {
                if let Ok(text) = to_string(&document.workflow, format) {
                    let again = parse(&text, format).expect("written definitions read back");
                    prop_assert_eq!(&again.workflow, &document.workflow);
                }
            }
        }
        let text = tree.to_string();
        let _ = parse(&text, Format::Json);
        let _ = parse(&text, Format::Yaml);
        let _ = parse(&text, Format::Toml);
    }

    #[test]
    fn random_text_never_panics(text in "[\\[\\]{}a-z0-9=:\"'.,\\- \n#@!&*|>]{0,200}") {
        for format in Format::ALL {
            let _ = parse(&text, format);
            let _ = parse_manifest(&text, format);
        }
    }
}
