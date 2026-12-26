//! One sandboxed Lua 5.4 state per load or execution.
//!
//! A state has the base library without `load`, `loadfile`, `dofile`, `require` and
//! `collectgarbage`, plus `table`, `string` (without `string.dump`), `utf8` and `math` (without
//! `math.random` and `math.randomseed`). There is no `io`, `os`, `package`, `debug` or
//! `coroutine`. Chunks load as text only. A memory limit bounds allocation and an instruction
//! hook enforces the deadline and the call depth.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Instant;

use bcode_workflow::script::{
    Awaited, Handle, Join, LogLevel, ScriptCallError, ScriptContext, ScriptFailure,
    ScriptFailureKind, ScriptLimits,
};
use mlua::chunk::ChunkMode;
use mlua::{HookTriggers, Lua, LuaOptions, LuaSerdeExt, MultiValue, StdLib, Table, Value, VmState};

const PRELUDE: &str = include_str!("prelude.lua");

/// Instructions between deadline checks.
const HOOK_INTERVAL: u32 = 1_000;

/// Bytes of [`ScriptLimits::max_stack_bytes`] one call takes: about a Lua frame with a few
/// locals.
const FRAME_BYTES: usize = 256;

/// Why an execution stopped short of returning.
#[derive(Default)]
pub struct Halts {
    pub suspended: Cell<bool>,
    pub timed_out: Cell<bool>,
    pub exhausted: Cell<bool>,
}

/// A Lua state with limits applied and `wf` installed.
pub struct Session {
    pub lua: Lua,
    pub halts: Rc<Halts>,
}

const fn serialize_options() -> mlua::serde::SerializeOptions {
    mlua::serde::SerializeOptions::new()
        .set_array_metatable(true)
        .serialize_none_to_null(false)
        .serialize_unit_to_null(false)
}

const fn deserialize_options() -> mlua::serde::DeserializeOptions {
    mlua::serde::DeserializeOptions::new()
        .deny_unsupported_types(true)
        .deny_recursive_tables(true)
        .sort_keys(true)
}

/// A Lua value as JSON.
pub fn to_json(lua: &Lua, value: Value) -> mlua::Result<serde_json::Value> {
    lua.from_value_with(value, deserialize_options())
}

fn to_lua(lua: &Lua, value: &serde_json::Value) -> mlua::Result<Value> {
    lua.to_value_with(value, serialize_options())
}

/// `(value, nil)` or `(nil, error)`, the shape the prelude's `call` expects.
fn reply<T: serde::Serialize>(
    lua: &Lua,
    result: Result<T, ScriptCallError>,
) -> mlua::Result<(Value, Value)> {
    match result {
        Ok(value) => Ok((lua.to_value_with(&value, serialize_options())?, Value::Nil)),
        Err(error) => Ok((Value::Nil, to_lua(lua, &error.to_value())?)),
    }
}

fn unavailable() -> ScriptCallError {
    ScriptCallError::new(
        "unavailable",
        "wf calls run only inside the entry point, not at module scope",
    )
}

fn invalid(error: &mlua::Error) -> ScriptCallError {
    ScriptCallError::new("invalid_call", error.to_string())
}

fn join_of(how: &str) -> Result<Join, ScriptCallError> {
    match how {
        "all" => Ok(Join::All),
        "all_settled" => Ok(Join::AllSettled),
        "any" => Ok(Join::Any),
        other => Err(ScriptCallError::new(
            "invalid_call",
            format!("unknown join {other}"),
        )),
    }
}

fn level_of(level: &str) -> LogLevel {
    match level {
        "debug" => LogLevel::Debug,
        "warn" => LogLevel::Warn,
        "error" => LogLevel::Error,
        _ => LogLevel::Info,
    }
}

impl Session {
    /// A state bounded by `limits` with `wf` bound to `context`. Without one, as at module scope
    /// during a load, `wf` calls that need it fail as unavailable, `wf.log` does nothing, and
    /// `wf.input` and `wf.params` are nil.
    pub fn new(limits: &ScriptLimits, context: Option<&ScriptContext>) -> mlua::Result<Self> {
        let lua = Lua::new_with(
            StdLib::TABLE | StdLib::STRING | StdLib::UTF8 | StdLib::MATH,
            LuaOptions::default(),
        )?;
        lua.set_memory_limit(limits.max_memory_bytes)?;
        let globals = lua.globals();
        for name in ["load", "loadfile", "dofile", "require", "collectgarbage"] {
            globals.raw_set(name, Value::Nil)?;
        }
        globals
            .get::<Table>("string")?
            .raw_set("dump", Value::Nil)?;
        let math: Table = globals.get("math")?;
        math.raw_set("random", Value::Nil)?;
        math.raw_set("randomseed", Value::Nil)?;

        let halts = Rc::new(Halts::default());
        let deadline = Instant::now() + limits.max_execution;
        let watched = Rc::clone(&halts);
        let max_depth = (limits.max_stack_bytes / FRAME_BYTES).max(1);
        lua.set_hook(
            HookTriggers::new().every_nth_instruction(HOOK_INTERVAL),
            move |lua, _| {
                if watched.timed_out.get() || Instant::now() >= deadline {
                    watched.timed_out.set(true);
                    return Err(mlua::Error::runtime("the script ran past its time limit"));
                }
                if lua.inspect_stack(max_depth, |_| ()).is_some() {
                    return Err(mlua::Error::runtime(format!(
                        "stack overflow: calls are nested more than {max_depth} deep"
                    )));
                }
                Ok(VmState::Continue)
            },
        )?;
        globals.raw_set("__wf", natives(&lua, context, &halts)?)?;
        lua.load(PRELUDE)
            .set_name("=prelude")
            .set_mode(ChunkMode::Text)
            .exec()?;
        Ok(Self { lua, halts })
    }

    /// The limit this execution breached, if any. Once breached, the execution fails with it
    /// however it ended, even when the script caught the error and returned.
    pub fn breached(&self) -> Option<ScriptFailure> {
        if self.halts.timed_out.get() {
            return Some(ScriptFailure::new(
                ScriptFailureKind::TimeLimit,
                "the script ran past its time limit",
            ));
        }
        self.halts.exhausted.get().then(|| {
            ScriptFailure::new(
                ScriptFailureKind::MemoryLimit,
                "the script used more than its memory limit",
            )
        })
    }

    /// How a failed evaluation should be reported: a limit when one was hit, otherwise `kind`
    /// with the error's text.
    pub fn failure(&self, kind: ScriptFailureKind, error: &mlua::Error) -> ScriptFailure {
        if is_memory_error(error) {
            self.halts.exhausted.set(true);
        }
        self.breached()
            .unwrap_or_else(|| ScriptFailure::new(kind, error.to_string()))
    }
}

/// Whether `error` is an allocation failure: the interpreter's own, which only its status
/// reports, or one a host call hit. A script raising the same message is not one.
pub fn is_memory_error(error: &mlua::Error) -> bool {
    match error {
        mlua::Error::MemoryError(_) => true,
        mlua::Error::CallbackError { cause, .. } | mlua::Error::WithContext { cause, .. } => {
            is_memory_error(cause)
        }
        _ => false,
    }
}

#[allow(clippy::too_many_lines)]
fn natives(lua: &Lua, context: Option<&ScriptContext>, halts: &Rc<Halts>) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    let bound = context.cloned();

    let context = bound.clone();
    table.raw_set(
        "spawn",
        lua.create_function(move |lua, request: Value| {
            let result = context
                .as_ref()
                .ok_or_else(unavailable)
                .and_then(|context| {
                    let request = to_json(lua, request).map_err(|error| invalid(&error))?;
                    context.spawn_value(request).map(|handle| handle.0)
                });
            reply(lua, result)
        })?,
    )?;
    let context = bound.clone();
    table.raw_set(
        "join",
        lua.create_function(move |lua, (ids, how): (Vec<u32>, String)| {
            let result = context
                .as_ref()
                .ok_or_else(unavailable)
                .and_then(|context| {
                    let handles: Vec<Handle> = ids.into_iter().map(Handle).collect();
                    context
                        .join(&handles, join_of(&how)?)
                        .map(|handle| handle.0)
                });
            reply(lua, result)
        })?,
    )?;
    let context = bound.clone();
    table.raw_set(
        "value",
        lua.create_function(move |lua, value: Value| {
            let result = context
                .as_ref()
                .ok_or_else(unavailable)
                .and_then(|context| {
                    let value = to_json(lua, value).map_err(|error| invalid(&error))?;
                    Ok(context.value(value).0)
                });
            reply(lua, result)
        })?,
    )?;
    let context = bound.clone();
    table.raw_set(
        "await",
        lua.create_function(move |lua, id: u32| {
            let awaited = context
                .as_ref()
                .ok_or_else(unavailable)
                .and_then(|context| context.await_handle(Handle(id)));
            let mut values = MultiValue::new();
            match awaited {
                Ok(Awaited::Ready(value)) => {
                    values.push_back(Value::String(lua.create_string("ready")?));
                    values.push_back(to_lua(lua, &value)?);
                }
                Ok(Awaited::Pending) => {
                    values.push_back(Value::String(lua.create_string("pending")?));
                }
                Ok(Awaited::Failed(error)) | Err(error) => {
                    values.push_back(Value::String(lua.create_string("failed")?));
                    values.push_back(to_lua(lua, &error.to_value())?);
                }
            }
            Ok(values)
        })?,
    )?;
    let context = bound.clone();
    table.raw_set(
        "now",
        lua.create_function(move |lua, key: Option<String>| {
            reply(
                lua,
                context
                    .as_ref()
                    .ok_or_else(unavailable)
                    .and_then(|context| context.now(key.as_deref())),
            )
        })?,
    )?;
    let context = bound.clone();
    table.raw_set(
        "log",
        lua.create_function(move |_, (level, message): (String, String)| {
            if let Some(context) = &context {
                context.log(level_of(&level), message);
            }
            Ok(())
        })?,
    )?;
    let context = bound.clone();
    table.raw_set(
        "doc_get",
        lua.create_function(move |lua, id: String| {
            reply(
                lua,
                context
                    .as_ref()
                    .ok_or_else(unavailable)
                    .and_then(|context| context.document(&id)),
            )
        })?,
    )?;
    let context = bound.clone();
    table.raw_set(
        "doc_set",
        lua.create_function(move |lua, (id, value): (String, Value)| {
            let result = context
                .as_ref()
                .ok_or_else(unavailable)
                .and_then(|context| {
                    let value = to_json(lua, value).map_err(|error| invalid(&error))?;
                    context.set_document(&id, value).map(|()| true)
                });
            reply(lua, result)
        })?,
    )?;
    let context = bound.clone();
    table.raw_set(
        "open_scope",
        lua.create_function(move |lua, key: Option<String>| {
            reply(
                lua,
                context
                    .as_ref()
                    .ok_or_else(unavailable)
                    .and_then(|context| context.open_scope(key.as_deref())),
            )
        })?,
    )?;
    let context = bound.clone();
    table.raw_set(
        "enter",
        lua.create_function(move |_, (scope, index): (String, usize)| {
            if let Some(context) = &context {
                context.enter_scope(&scope, index);
            }
            Ok(())
        })?,
    )?;
    let context = bound.clone();
    table.raw_set(
        "leave",
        lua.create_function(move |_, ()| {
            if let Some(context) = &context {
                context.leave_scope();
            }
            Ok(())
        })?,
    )?;
    let context = bound.clone();
    table.raw_set(
        "input",
        lua.create_function(move |lua, ()| {
            context
                .as_ref()
                .map_or(Ok(Value::Nil), |context| to_lua(lua, &context.input()))
        })?,
    )?;
    let context = bound.clone();
    table.raw_set(
        "params",
        lua.create_function(move |lua, ()| {
            context
                .as_ref()
                .map_or(Ok(Value::Nil), |context| to_lua(lua, &context.params()))
        })?,
    )?;
    let flags = Rc::clone(halts);
    table.raw_set(
        "suspend",
        lua.create_function(move |_, ()| {
            flags.suspended.set(true);
            Ok(())
        })?,
    )?;
    let flags = Rc::clone(halts);
    table.raw_set(
        "exhausted",
        lua.create_function(move |_, ()| {
            flags.exhausted.set(true);
            Ok(())
        })?,
    )?;
    table.raw_set(
        "is_memory_error",
        lua.create_function(|_, value: Value| {
            Ok(matches!(value, Value::Error(error) if is_memory_error(&error)))
        })?,
    )?;
    let flags = Rc::clone(halts);
    let context = bound;
    table.raw_set(
        "halted",
        lua.create_function(move |_, ()| {
            Ok(flags.suspended.get()
                || flags.timed_out.get()
                || flags.exhausted.get()
                || context
                    .as_ref()
                    .is_some_and(|context| context.fatal().is_some()))
        })?,
    )?;
    Ok(table)
}
