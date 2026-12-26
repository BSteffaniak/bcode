#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Lua script workflows on Lua 5.4.
//!
//! [`runtime`] is a [`ScriptRuntime`] for the language `lua`, reading `.lua` files. A script
//! chunk returns its module:
//!
//! * a function, or a table with a `main` function, is the entry point, run as one
//!   `bcode.script` task with `wf` as its argument (`wf` is also a global);
//! * a table with a `workflow` field instead makes the file a static definition, read exactly
//!   like TOML;
//! * when what is returned gives no entry point, a global `main` function is one;
//! * the table's `outline` declares the children for previews, and `meta` gives schemas.
//!
//! Child calls return handles; `handle:await()` gives a child's output or raises its error as
//! a table with `code` and `message`. Awaiting an unfinished child halts the execution in a way
//! `pcall` cannot catch, and the script reruns from the top once the child settles.
//!
//! Scripts are sandboxed: only `wf`, the base library without code loading and
//! `collectgarbage`, and the `table`, `string`, `utf8` and `math` libraries without
//! `string.dump` and randomness. There is no `io`, `os`, `package`, `debug` or `coroutine`, and
//! `wf.now()` is the only clock.
//!
//! `pairs` and `next` go through a table in key order (numbers, strings, then booleans), so a
//! rerun repeats it. More than one key of another type, such as a table, has no order that lasts
//! and raises an error. The address in `tostring` of a table or function still differs on every
//! run.
//!
//! Lua keeps its call stack on the heap, so [`ScriptLimits::max_stack_bytes`] is applied as a
//! call depth of one frame per 256 bytes, checked every thousand instructions; past it the script
//! gets a `stack overflow` error.
//!
//! An empty table a script creates becomes the JSON object `{}`, not an empty list. JSON `null`
//! becomes `nil`, so `ipairs` and `#` can miss elements of a list that holds one, such as the
//! outputs of `wf.all`.

mod lua;
mod plugin;

use std::sync::Arc;

use bcode_workflow::script::{
    ScriptContext, ScriptExports, ScriptFailure, ScriptFailureKind, ScriptLimits, ScriptMeta,
    ScriptModule, ScriptResult, ScriptRuntime, ScriptSource,
};
use bcode_workflow_models::{Diagnostic, ScriptOutline};
use mlua::chunk::ChunkMode;
use mlua::{Function, Value};

use self::lua::{Session, to_json};

/// The language id stored in `script` steps.
pub const LANGUAGE: &str = "lua";

const EXTENSIONS: [&str; 1] = ["lua"];

/// The Lua script runtime.
#[derive(Debug, Clone, Copy, Default)]
pub struct LuaRuntime;

/// The Lua script runtime.
#[must_use]
pub fn runtime() -> Arc<dyn ScriptRuntime> {
    Arc::new(LuaRuntime)
}

/// Run the chunk `code` named `name`, returning its module value.
fn evaluate(session: &Session, name: &str, code: &str) -> mlua::Result<Value> {
    session
        .lua
        .load(code)
        .set_name(format!("={name}"))
        .set_mode(ChunkMode::Text)
        .eval()
}

/// The entry point of a module value: the value itself, its `main`, or a global `main`.
fn entry(session: &Session, module: &Value) -> Option<Function> {
    match module {
        Value::Function(function) => Some(function.clone()),
        Value::Table(table) => table.get::<Option<Function>>("main").ok().flatten(),
        _ => None,
    }
    .or_else(|| {
        session
            .lua
            .globals()
            .get::<Option<Function>>("main")
            .ok()
            .flatten()
    })
}

fn field(
    session: &Session,
    module: &Value,
    name: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<serde_json::Value> {
    let Value::Table(table) = module else {
        return None;
    };
    let value: Value = table.get(name).ok()?;
    if value.is_nil() {
        return None;
    }
    to_json(&session.lua, value)
        .map_err(|error| {
            diagnostics.push(Diagnostic::error(
                "invalid_export",
                format!("{name} is not JSON: {error}"),
            ));
        })
        .ok()
}

fn read_exports(session: &Session, module: &Value) -> Result<ScriptExports, Vec<Diagnostic>> {
    if !matches!(module, Value::Nil | Value::Function(_) | Value::Table(_)) {
        return Err(vec![Diagnostic::error(
            "module_error",
            format!(
                "a script returns a function or a table, not a {}",
                module.type_name()
            ),
        )]);
    }
    let mut diagnostics = Vec::new();
    let workflow = field(session, module, "workflow", &mut diagnostics);
    let outline = field(session, module, "outline", &mut diagnostics).and_then(|value| {
        serde_json::from_value::<ScriptOutline>(value)
            .map_err(|error| {
                diagnostics.push(
                    Diagnostic::error("invalid_outline", format!("outline: {error}"))
                        .on_field("outline"),
                );
            })
            .ok()
    });
    let meta = field(session, module, "meta", &mut diagnostics).map_or_default(|value| {
        serde_json::from_value::<ScriptMeta>(value).unwrap_or_else(|error| {
            diagnostics
                .push(Diagnostic::error("invalid_meta", format!("meta: {error}")).on_field("meta"));
            ScriptMeta::default()
        })
    });
    if !diagnostics.is_empty() {
        return Err(diagnostics);
    }
    Ok(ScriptExports {
        workflow,
        outline,
        meta,
        runnable: entry(session, module).is_some(),
    })
}

fn load_diagnostic(session: &Session, error: &mlua::Error) -> Diagnostic {
    let failure = session.failure(ScriptFailureKind::Invalid, error);
    let code = match failure.kind {
        ScriptFailureKind::TimeLimit | ScriptFailureKind::MemoryLimit => failure.kind.code(),
        _ if matches!(error, mlua::Error::SyntaxError { .. }) => "syntax_error",
        _ => "module_error",
    };
    Diagnostic::error(code, failure.message)
}

impl ScriptRuntime for LuaRuntime {
    fn language(&self) -> &'static str {
        LANGUAGE
    }

    fn extensions(&self) -> &[&str] {
        &EXTENSIONS
    }

    fn load(
        &self,
        source: &ScriptSource,
        limits: &ScriptLimits,
    ) -> Result<ScriptModule, Vec<Diagnostic>> {
        let session = Session::new(limits, None)
            .map_err(|error| vec![Diagnostic::error("module_error", error.to_string())])?;
        let module = evaluate(&session, &source.name, &source.text);
        if let Some(failure) = session.breached() {
            return Err(vec![Diagnostic::error(
                failure.kind.code(),
                failure.message,
            )]);
        }
        let module = module.map_err(|error| vec![load_diagnostic(&session, &error)])?;
        let exports = read_exports(&session, &module)?;
        Ok(ScriptModule {
            language: LANGUAGE.to_owned(),
            name: source.name.clone(),
            code: source.text.clone(),
            exports,
        })
    }

    fn run(&self, module: &ScriptModule, context: ScriptContext) -> ScriptResult {
        let session = match Session::new(&context.limits(), Some(&context)) {
            Ok(session) => session,
            Err(error) => {
                return ScriptResult::Failed(ScriptFailure::new(
                    ScriptFailureKind::Invalid,
                    format!("cannot start Lua: {error}"),
                ));
            }
        };
        let outcome = evaluate(&session, &module.name, &module.code).and_then(|value| {
            let Some(main) = entry(&session, &value) else {
                return Err(mlua::Error::runtime(format!(
                    "{} returns no function and no main",
                    module.name
                )));
            };
            let wf: Value = session.lua.globals().get("wf")?;
            main.call::<Value>(wf)
        });
        if let Some(failure) = session.breached() {
            return ScriptResult::Failed(failure);
        }
        if session.halts.suspended.get() {
            return ScriptResult::Suspended;
        }
        match outcome {
            Ok(value) => match to_json(&session.lua, value) {
                Ok(value) => ScriptResult::Completed(value),
                Err(error) => ScriptResult::Failed(ScriptFailure::new(
                    ScriptFailureKind::Invalid,
                    format!("the script's result is not JSON: {error}"),
                )),
            },
            Err(error) => ScriptResult::Failed(session.failure(ScriptFailureKind::Thrown, &error)),
        }
    }
}

pub use self::plugin::{LuaRuntimePlugin, PLUGIN_ID, linked_runtime};

bcode_plugin_sdk::declared_plugin!(
    LuaRuntimePlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [(
        bcode_workflow_models::contract::runtime::SERVICE_DESCRIPTOR,
        bcode_workflow_models::bpdl::SERVICE_PACKAGES
    )],
);
