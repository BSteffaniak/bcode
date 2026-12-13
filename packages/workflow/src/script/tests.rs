//! The conformance suite against a runtime whose "scripts" are Rust functions.
//!
//! It checks the engine side of script workflows (keys, reattachment, joins, suspension,
//! documents, discovery) without an embedded language. A source names its program.

use std::sync::Arc;

use bcode_workflow_models::{Diagnostic, OutlineStep, ScriptOutline};
use serde_json::{Value, json};

use super::conformance::{ECHO_KIND, FAIL_KIND, Fixtures, GATE_KIND, STATIC_TOML, Scenario};
use super::{
    Awaited, Handle, Join, LogLevel, ScriptCallError, ScriptContext, ScriptExports, ScriptFailure,
    ScriptFailureKind, ScriptLimits, ScriptModule, ScriptResult, ScriptRuntime, ScriptRuntimes,
    ScriptSource,
};

/// Why a program stopped early.
enum Flow {
    Suspend,
    Fail(ScriptFailure),
}

type Step<T> = Result<T, Flow>;

fn thrown(error: &ScriptCallError) -> Flow {
    Flow::Fail(ScriptFailure::new(
        ScriptFailureKind::Thrown,
        format!("{}: {}", error.code, error.message),
    ))
}

fn settle(context: &ScriptContext, handle: Handle) -> Step<Result<Value, ScriptCallError>> {
    match context.await_handle(handle) {
        Ok(Awaited::Ready(value)) => Ok(Ok(value)),
        Ok(Awaited::Failed(error)) | Err(error) => Ok(Err(error)),
        Ok(Awaited::Pending) => Err(Flow::Suspend),
    }
}

fn get(context: &ScriptContext, handle: Handle) -> Step<Value> {
    settle(context, handle)?.map_err(|error| thrown(&error))
}

fn spawn(context: &ScriptContext, request: Value) -> Step<Handle> {
    context.spawn_value(request).map_err(|error| thrown(&error))
}

fn step(context: &ScriptContext, kind: &str, input: &Value) -> Step<Handle> {
    spawn(
        context,
        json!({ "op": "step", "kind": kind, "input": input }),
    )
}

fn keyed(context: &ScriptContext, kind: &str, input: &Value, key: &str) -> Step<Handle> {
    spawn(
        context,
        json!({ "op": "step", "kind": kind, "input": input, "key": key }),
    )
}

fn join(context: &ScriptContext, handles: &[Handle], how: Join) -> Step<Handle> {
    context.join(handles, how).map_err(|error| thrown(&error))
}

fn sequential(context: &ScriptContext) -> Step<Value> {
    let a = get(context, step(context, ECHO_KIND, &json!(1))?)?;
    let next = a.as_i64().unwrap_or_default() + 1;
    let b = get(context, step(context, ECHO_KIND, &json!(next))?)?;
    Ok(json!([a, b]))
}

fn gates(context: &ScriptContext, names: &[&str]) -> Step<Vec<Handle>> {
    names
        .iter()
        .map(|name| step(context, GATE_KIND, &json!(name)))
        .collect()
}

fn fan_out_all(context: &ScriptContext) -> Step<Value> {
    let handles = gates(context, &["a", "b", "c"])?;
    get(context, join(context, &handles, Join::All)?)
}

fn all_fails_fast(context: &ScriptContext) -> Step<Value> {
    let handles = [
        step(context, FAIL_KIND, &json!("x"))?,
        step(context, GATE_KIND, &json!("slow"))?,
    ];
    Ok(
        match settle(context, join(context, &handles, Join::All)?)? {
            Ok(_) => json!("unreachable"),
            Err(error) => json!(error.code),
        },
    )
}

fn any(context: &ScriptContext) -> Step<Value> {
    let handles = gates(context, &["a", "b"])?;
    get(context, join(context, &handles, Join::Any)?)
}

fn all_settled(context: &ScriptContext) -> Step<Value> {
    let handles = [
        step(context, ECHO_KIND, &json!(1))?,
        step(context, FAIL_KIND, &json!("x"))?,
    ];
    get(context, join(context, &handles, Join::AllSettled)?)
}

fn keys(context: &ScriptContext) -> Step<Value> {
    get(context, step(context, ECHO_KIND, &json!(1))?)?;
    get(context, keyed(context, ECHO_KIND, &json!(2), "named")?)?;
    get(context, step(context, ECHO_KIND, &json!(3))?)?;
    Ok(json!("ok"))
}

fn phase(context: &ScriptContext) -> Step<Option<Value>> {
    let phase = context.document("phase").map_err(|error| thrown(&error))?;
    context
        .set_document("phase", json!(1))
        .map_err(|error| thrown(&error))?;
    Ok(phase)
}

fn reordered(context: &ScriptContext) -> Step<Value> {
    if phase(context)?.is_none() {
        get(context, step(context, GATE_KIND, &json!("g"))?)?;
    } else {
        get(context, step(context, ECHO_KIND, &json!("e"))?)?;
    }
    Ok(json!("unreachable"))
}

fn reordered_explicit(context: &ScriptContext) -> Step<Value> {
    let handles = if phase(context)?.is_none() {
        let gate = keyed(context, GATE_KIND, &json!("g"), "gate")?;
        [gate, keyed(context, ECHO_KIND, &json!("e"), "echo")?]
    } else {
        let echo = keyed(context, ECHO_KIND, &json!("e"), "echo")?;
        [echo, keyed(context, GATE_KIND, &json!("g"), "gate")?]
    };
    get(context, join(context, &handles, Join::All)?)
}

fn wait_and_sleep(context: &ScriptContext) -> Step<Value> {
    let v = get(
        context,
        spawn(
            context,
            json!({ "op": "wait", "signal": "approval", "key": "approve" }),
        )?,
    )?;
    get(
        context,
        spawn(context, json!({ "op": "sleep", "duration_ms": 5000 }))?,
    )?;
    let slept = context.now(None).map_err(|error| thrown(&error))?;
    Ok(json!({ "v": v, "slept": slept }))
}

fn context_scenario(context: &ScriptContext) -> Step<Value> {
    context.log(LogLevel::Info, "hello");
    let now = context.now(None).map_err(|error| thrown(&error))?;
    let input = context.input();
    context
        .set_document("note", json!({ "n": input["n"] }))
        .map_err(|error| thrown(&error))?;
    let doc = context.document("note").map_err(|error| thrown(&error))?;
    Ok(json!({ "input": input, "params": context.params(), "now": now, "doc": doc }))
}

fn map_function(context: &ScriptContext) -> Step<Value> {
    let scope = context.open_scope(None).map_err(|error| thrown(&error))?;
    let mut handles = Vec::new();
    for (index, item) in [1, 2, 3].into_iter().enumerate() {
        context.enter_scope(&scope, index);
        let handle = step(context, ECHO_KIND, &json!(item * 10));
        context.leave_scope();
        handles.push(handle?);
    }
    get(context, join(context, &handles, Join::All)?)
}

fn map_spec(context: &ScriptContext) -> Step<Value> {
    let handle = spawn(
        context,
        json!({
            "op": "map",
            "items": [1, 2],
            "body": { "step": { "key": "e", "kind": ECHO_KIND, "input": "item" } },
            "join": "fail_fast",
        }),
    )?;
    get(context, handle)
}

fn call(context: &ScriptContext) -> Step<Value> {
    let handle = spawn(
        context,
        json!({ "op": "call", "workflow": "conformance-child", "input": 5 }),
    )?;
    get(context, handle)
}

fn rerun_limit(context: &ScriptContext) -> Step<Value> {
    for n in 1..=3 {
        get(context, step(context, ECHO_KIND, &json!(n))?)?;
    }
    Ok(json!("done"))
}

type Program = fn(&ScriptContext) -> Step<Value>;

fn program(name: &str) -> Option<Program> {
    Some(match name {
        "sequential" => sequential,
        "fan_out_all" => fan_out_all,
        "all_fails_fast" => all_fails_fast,
        "any" => any,
        "all_settled" => all_settled,
        "keys" => keys,
        "reordered" => reordered,
        "reordered_explicit" => reordered_explicit,
        "wait_and_sleep" => wait_and_sleep,
        "context" => context_scenario,
        "map_function" => map_function,
        "map_spec" => map_spec,
        "call" => call,
        "rerun_limit" => rerun_limit,
        "thrown" => |_| {
            Err(Flow::Fail(ScriptFailure::new(
                ScriptFailureKind::Thrown,
                "nope",
            )))
        },
        "outline" => |_| Ok(Value::Null),
        _ => return None,
    })
}

/// A runtime whose sources name Rust programs.
struct RustRuntime;

impl ScriptRuntime for RustRuntime {
    fn language(&self) -> &'static str {
        "rust"
    }

    fn extensions(&self) -> &[&str] {
        &["rsw"]
    }

    fn load(
        &self,
        source: &ScriptSource,
        _: &ScriptLimits,
    ) -> Result<ScriptModule, Vec<Diagnostic>> {
        let name = source.text.trim();
        let mut exports = ScriptExports::default();
        if name == "static" {
            let tree: Value = toml::from_str(STATIC_TOML)
                .map_err(|error| vec![Diagnostic::error("syntax_error", error.to_string())])?;
            exports.workflow = Some(tree);
        } else if program(name).is_some() {
            exports.runnable = true;
        } else {
            return Err(vec![Diagnostic::error(
                "syntax_error",
                format!("no program named {name}"),
            )]);
        }
        if name == "outline" {
            exports.outline = Some(ScriptOutline {
                steps: vec![
                    OutlineStep {
                        key: "lint".into(),
                        kind: "agent".into(),
                        needs: Vec::new(),
                        label: None,
                    },
                    OutlineStep {
                        key: "approve".into(),
                        kind: "wait".into(),
                        needs: vec!["lint".into()],
                        label: None,
                    },
                ],
            });
        }
        Ok(ScriptModule {
            language: self.language().to_owned(),
            name: source.name.clone(),
            code: name.to_owned(),
            exports,
        })
    }

    fn run(&self, module: &ScriptModule, context: ScriptContext) -> ScriptResult {
        let Some(program) = program(&module.code) else {
            return ScriptResult::Failed(ScriptFailure::new(
                ScriptFailureKind::Invalid,
                "unknown program",
            ));
        };
        match program(&context) {
            Ok(value) => ScriptResult::Completed(value),
            Err(Flow::Suspend) => ScriptResult::Suspended,
            Err(Flow::Fail(failure)) => ScriptResult::Failed(failure),
        }
    }
}

struct RustFixtures;

impl Fixtures for RustFixtures {
    fn runtime(&self) -> Arc<dyn ScriptRuntime> {
        Arc::new(RustRuntime)
    }

    fn extension(&self) -> &'static str {
        "rsw"
    }

    fn source(&self, scenario: Scenario) -> Option<String> {
        let name = match scenario {
            Scenario::Sequential => "sequential",
            Scenario::FanOutAll => "fan_out_all",
            Scenario::AllFailsFast => "all_fails_fast",
            Scenario::Any => "any",
            Scenario::AllSettled => "all_settled",
            Scenario::Keys => "keys",
            Scenario::Reordered => "reordered",
            Scenario::ReorderedExplicit => "reordered_explicit",
            Scenario::WaitAndSleep => "wait_and_sleep",
            Scenario::Context => "context",
            Scenario::MapFunction => "map_function",
            Scenario::MapSpec => "map_spec",
            Scenario::Call => "call",
            Scenario::RerunLimit => "rerun_limit",
            Scenario::Thrown => "thrown",
            Scenario::Outline => "outline",
            Scenario::StaticDefinition => "static",
            // Limits and sandboxing belong to embedded languages.
            Scenario::TimeLimit
            | Scenario::MemoryLimit
            | Scenario::SwallowedTimeLimit
            | Scenario::SwallowedMemoryLimit
            | Scenario::ImitatedLimit
            | Scenario::ConcurrentBranches
            | Scenario::ModuleTimeLimit
            | Scenario::ModuleMemoryLimit
            | Scenario::ModuleLargeExport
            | Scenario::Sandbox
            | Scenario::Stalled => return None,
        };
        Some(name.to_owned())
    }
}

crate::script_conformance_tests!(RustFixtures);

#[test]
fn runtimes_are_found_by_language_and_extension() {
    let mut runtimes = ScriptRuntimes::new();
    runtimes.register(Arc::new(RustRuntime));
    assert!(runtimes.get("rust").is_some());
    assert!(runtimes.for_extension("RSW").is_some());
    let (name, runtime) = runtimes
        .for_workflow_file("review.workflow.rsw")
        .expect("a script workflow file");
    assert_eq!(name, "review");
    assert_eq!(runtime.language(), "rust");
    assert!(runtimes.for_workflow_file(".workflow.rsw").is_none());
    assert!(runtimes.for_workflow_file("review.rsw").is_none());
    assert!(runtimes.for_workflow_file("review.workflow.toml").is_none());
}
