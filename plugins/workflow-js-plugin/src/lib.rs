#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! JavaScript and TypeScript script workflows on `QuickJS`.
//!
//! [`runtime`] is a [`ScriptRuntime`] for the language `js`, reading `.js`, `.mjs` and `.ts`
//! files. A script is an ES module:
//!
//! * `export default async function (wf) { ... }` (or `export async function main(wf)`) is the
//!   entry point, run as one `bcode.script` task;
//! * `export const workflow = { ... }` instead makes the file a static definition, read exactly
//!   like TOML; `outline`, `meta` and any entry point are then not used;
//! * `export const outline = [{ key, kind, needs }]` declares the children for previews;
//! * `export const meta = { description, input, output, params }` gives schemas.
//!
//! Unknown keys in `outline` entries and `meta` are ignored.
//!
//! TypeScript types are stripped in place before evaluation; syntax that would need code
//! generation, such as `enum`, is rejected. [`WF_TYPES`] is a declaration file for the `wf`
//! API.
//!
//! Scripts are sandboxed: there is no module loader (so no `import`, and no `std` or `os`
//! modules), no filesystem, network or process access, no `performance`, `Date.now()`,
//! argument-less `new Date()` or `Math.random()`. `wf.now()` is the engine clock.
//!
//! A value passed to a `wf` call must not hold a promise or a handle that was not awaited: the
//! call throws `invalid_call`. The members of `wf.all`, `wf.allSettled` and `wf.any` may
//! themselves be handles. The entry point must not return one inside an object or array either: it
//! would silently become `{}`. `wf.map` with an async mapper returns a promise, not a handle.

mod plugin;
mod quickjs;
mod typescript;

use std::sync::Arc;

use bcode_workflow::script::{
    ScriptContext, ScriptExports, ScriptFailure, ScriptFailureKind, ScriptLimits, ScriptMeta,
    ScriptModule, ScriptResult, ScriptRuntime, ScriptSource,
};
use bcode_workflow_models::{Diagnostic, ScriptOutline};
use rquickjs::{Ctx, Object, Value};

use self::quickjs::{Session, drain, evaluate, exception_text, install};
pub use self::typescript::{is_typescript, strip_types};

/// The language id stored in `script` steps.
pub const LANGUAGE: &str = "js";

/// A TypeScript declaration file for the `wf` API.
pub const WF_TYPES: &str = include_str!("../wf.d.ts");

const EXTENSIONS: [&str; 3] = ["js", "mjs", "ts"];

/// The `QuickJS` script runtime.
#[derive(Debug, Clone, Copy, Default)]
pub struct JsRuntime;

/// The JavaScript and TypeScript script runtime.
#[must_use]
pub fn runtime() -> Arc<dyn ScriptRuntime> {
    Arc::new(JsRuntime)
}

fn diagnostic(failure: &ScriptFailure, text: &str) -> Diagnostic {
    let code = match failure.kind {
        ScriptFailureKind::TimeLimit | ScriptFailureKind::MemoryLimit => failure.kind.code(),
        _ if text.starts_with("SyntaxError") => "syntax_error",
        _ => "module_error",
    };
    Diagnostic::error(code, failure.message.clone())
}

/// An export as JSON, `None` when the module does not export it or its value has no JSON form,
/// such as a function.
fn export_json<'js>(
    ctx: &Ctx<'js>,
    namespace: &Object<'js>,
    name: &str,
) -> Result<Option<serde_json::Value>, Diagnostic> {
    let value: Value = namespace
        .get(name)
        .map_err(|error| Diagnostic::error("module_error", error.to_string()))?;
    if value.is_undefined() {
        return Ok(None);
    }
    let text = match ctx.json_stringify(value) {
        Ok(Some(text)) => text
            .to_string()
            .map_err(|error| Diagnostic::error("invalid_export", error.to_string()))?,
        Ok(None) => return Ok(None),
        Err(error) => {
            return Err(Diagnostic::error(
                "invalid_export",
                format!("export {name} is not JSON: {}", exception_text(ctx, &error)),
            ));
        }
    };
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|error| Diagnostic::error("invalid_export", format!("export {name}: {error}")))
}

fn function<'js>(namespace: &Object<'js>, name: &str) -> Option<Value<'js>> {
    namespace
        .get::<_, Value>(name)
        .ok()
        .filter(Value::is_function)
}

fn read_exports<'js>(
    ctx: &Ctx<'js>,
    namespace: &Object<'js>,
) -> Result<ScriptExports, Vec<Diagnostic>> {
    let mut diagnostics = Vec::new();
    let mut read = |name: &str| {
        export_json(ctx, namespace, name).unwrap_or_else(|diagnostic| {
            diagnostics.push(diagnostic);
            None
        })
    };
    let workflow = read("workflow");
    let outline = read("outline");
    let meta = read("meta");
    let outline = outline.and_then(|value| {
        serde_json::from_value::<ScriptOutline>(value)
            .map_err(|error| {
                diagnostics.push(
                    Diagnostic::error("invalid_outline", format!("export outline: {error}"))
                        .on_field("outline"),
                );
            })
            .ok()
    });
    let meta = meta.map_or_default(|value| {
        serde_json::from_value::<ScriptMeta>(value).unwrap_or_else(|error| {
            diagnostics.push(
                Diagnostic::error("invalid_meta", format!("export meta: {error}")).on_field("meta"),
            );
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
        runnable: function(namespace, "default").is_some() || function(namespace, "main").is_some(),
    })
}

impl ScriptRuntime for JsRuntime {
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
        let code = if is_typescript(&source.name) {
            strip_types(&source.name, &source.text).map_err(|diagnostic| vec![diagnostic])?
        } else {
            source.text.clone()
        };
        let session = Session::new(limits)
            .map_err(|failure| vec![Diagnostic::error("module_error", failure.message)])?;
        let exports = session.context.with(|ctx| {
            let module_error = |error: &rquickjs::Error| {
                vec![Diagnostic::error(
                    "module_error",
                    exception_text(&ctx, error),
                )]
            };
            install(&ctx, None).map_err(|error| module_error(&error))?;
            let module = evaluate(&ctx, &source.name, &code).map_err(|error| {
                let text = exception_text(&ctx, &error);
                let failure = session.failure(ScriptFailureKind::Invalid, text.clone());
                vec![diagnostic(&failure, &text)]
            })?;
            let namespace = module.namespace().map_err(|error| module_error(&error))?;
            read_exports(&ctx, &namespace)
        });
        if let Some(failure) = session.breached() {
            return Err(vec![Diagnostic::error(
                failure.kind.code(),
                failure.message,
            )]);
        }
        let exports = exports?;
        Ok(ScriptModule {
            language: LANGUAGE.to_owned(),
            name: source.name.clone(),
            code,
            exports,
        })
    }

    fn run(&self, module: &ScriptModule, context: ScriptContext) -> ScriptResult {
        let session = match Session::new(&context.limits()) {
            Ok(session) => session,
            Err(failure) => return ScriptResult::Failed(failure),
        };
        let result = session.context.with(|ctx| {
            let failed = |error: &rquickjs::Error| {
                ScriptResult::Failed(
                    session.failure(ScriptFailureKind::Thrown, exception_text(&ctx, error)),
                )
            };
            let runner = match install(&ctx, Some(&context)) {
                Ok(runner) => runner,
                Err(error) => return failed(&error),
            };
            let namespace = match evaluate(&ctx, &module.name, &module.code)
                .and_then(|evaluated| evaluated.namespace())
            {
                Ok(namespace) => namespace,
                Err(error) => return failed(&error),
            };
            let Some(main) =
                function(&namespace, "default").or_else(|| function(&namespace, "main"))
            else {
                return ScriptResult::Failed(ScriptFailure::new(
                    ScriptFailureKind::Invalid,
                    format!("{} exports no default function or main", module.name),
                ));
            };
            let promise = match runner.call::<_, Value>((main,)).and_then(|value| {
                value
                    .into_promise()
                    .ok_or_else(|| rquickjs::Error::new_from_js("value", "promise"))
            }) {
                Ok(promise) => promise,
                Err(error) => return failed(&error),
            };
            if let Err(error) = drain(&ctx) {
                return failed(&error);
            }
            match promise.result::<Value>() {
                None => ScriptResult::Suspended,
                Some(Err(error)) => failed(&error),
                Some(Ok(value)) => completed(&ctx, value),
            }
        });
        session.breached().map_or(result, ScriptResult::Failed)
    }
}

fn completed<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> ScriptResult {
    let invalid = |message: String| {
        ScriptResult::Failed(ScriptFailure::new(ScriptFailureKind::Invalid, message))
    };
    let text = match ctx.json_stringify(value) {
        Ok(Some(text)) => match text.to_string() {
            Ok(text) => text,
            Err(error) => return invalid(error.to_string()),
        },
        Ok(None) => return ScriptResult::Completed(serde_json::Value::Null),
        Err(error) => {
            return invalid(format!(
                "the script's result is not JSON: {}",
                exception_text(ctx, &error)
            ));
        }
    };
    match serde_json::from_str(&text) {
        Ok(value) => ScriptResult::Completed(value),
        Err(error) => invalid(format!("the script's result is not JSON: {error}")),
    }
}

pub use self::plugin::{JsRuntimePlugin, PLUGIN_ID, linked_runtime};

bcode_plugin_sdk::declared_plugin!(
    JsRuntimePlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [(
        bcode_workflow_models::contract::runtime::SERVICE_DESCRIPTOR,
        bcode_workflow_models::bpdl::SERVICE_PACKAGES
    )],
);
