//! One sandboxed `QuickJS` interpreter per load or execution.
//!
//! A session has a heap limit, a stack limit and a deadline. The heap limit is enforced by the
//! session's allocator and the deadline by the interrupt handler. Either breach is recorded in
//! the session and is final: from then on the interrupt handler stops the script with an
//! uncatchable error at every check, and the execution fails with the breached limit whatever
//! the script did with the errors it saw. Limit breaches are never recognized by an error's
//! text, so a script cannot imitate a limit, and it cannot hide one by catching the error (which,
//! when the heap is full, can be a plain `null`) and returning normally.
//! Its context has the pure ECMAScript intrinsics only: no `performance`, no weak references
//! (their collection timing is not deterministic), no module loader, and none of the
//! `quickjs-libc` `std` or `os` modules. The prelude adds `wf` and `console`, and removes
//! randomness and most ambient time (see the crate documentation).

use std::cell::Cell;
use std::rc::Rc;
use std::time::Instant;

use bcode_workflow::script::{
    Awaited, Handle, Join, LogLevel, ScriptCallError, ScriptContext, ScriptFailure,
    ScriptFailureKind, ScriptLimits,
};
use rquickjs::allocator::{Allocator, RustAllocator};
use rquickjs::context::intrinsic::{
    Date, Eval, Json, MapSet, Promise as PromiseIntrinsic, Proxy, RegExp, RegExpCompiler,
    TypedArrays,
};
use rquickjs::{Context, Ctx, Function, Module, Object, Runtime, Value};
use serde::Serialize;
use serde_json::json;

const PRELUDE: &str = include_str!("prelude.js");

/// The intrinsics a script context gets.
type Intrinsics = (
    Date,
    Eval,
    RegExpCompiler,
    RegExp,
    Json,
    Proxy,
    MapSet,
    TypedArrays,
    PromiseIntrinsic,
);

/// Heap the allocator still grants once the limit was breached, so the engine can build the
/// uncatchable error that stops the script.
const BREACH_RESERVE_BYTES: usize = 256 * 1024;

/// The first limit a session breached. Shared by the allocator, the interrupt handler and the
/// session.
#[derive(Default)]
struct Breach(Cell<Option<ScriptFailureKind>>);

impl Breach {
    fn record(&self, kind: ScriptFailureKind) {
        if self.0.get().is_none() {
            self.0.set(Some(kind));
        }
    }

    const fn get(&self) -> Option<ScriptFailureKind> {
        self.0.get()
    }
}

/// The Rust global allocator with a byte budget. A request past the budget is refused and
/// recorded as a memory breach.
struct LimitedAllocator {
    limit: usize,
    used: usize,
    breach: Rc<Breach>,
}

impl LimitedAllocator {
    /// Whether `extra` more bytes fit, recording a breach when they do not.
    fn grant(&self, extra: usize) -> bool {
        let ceiling = if self.breach.get() == Some(ScriptFailureKind::MemoryLimit) {
            self.limit.saturating_add(BREACH_RESERVE_BYTES)
        } else {
            self.limit
        };
        if self.used.saturating_add(extra) <= ceiling {
            return true;
        }
        self.breach.record(ScriptFailureKind::MemoryLimit);
        false
    }

    fn track(&mut self, ptr: *mut u8) -> *mut u8 {
        if !ptr.is_null() {
            // SAFETY: `ptr` was just returned by `RustAllocator`.
            self.used += unsafe { RustAllocator::usable_size(ptr) };
        }
        ptr
    }
}

// SAFETY: every allocation is delegated to `RustAllocator`, which upholds the contract; this
// type only refuses requests (returning null, which the contract allows) and counts sizes.
unsafe impl Allocator for LimitedAllocator {
    fn alloc(&mut self, size: usize) -> *mut u8 {
        if !self.grant(size) {
            return std::ptr::null_mut();
        }
        let ptr = RustAllocator.alloc(size);
        self.track(ptr)
    }

    fn calloc(&mut self, count: usize, size: usize) -> *mut u8 {
        if !self.grant(count.saturating_mul(size)) {
            return std::ptr::null_mut();
        }
        let ptr = RustAllocator.calloc(count, size);
        self.track(ptr)
    }

    unsafe fn dealloc(&mut self, ptr: *mut u8) {
        // SAFETY: the caller passes a pointer this allocator returned.
        unsafe {
            self.used = self.used.saturating_sub(RustAllocator::usable_size(ptr));
            RustAllocator.dealloc(ptr);
        }
    }

    unsafe fn realloc(&mut self, ptr: *mut u8, new_size: usize) -> *mut u8 {
        // SAFETY: the caller passes a pointer this allocator returned.
        let old_size = unsafe { RustAllocator::usable_size(ptr) };
        if new_size > old_size && !self.grant(new_size - old_size) {
            return std::ptr::null_mut();
        }
        // SAFETY: as above; on failure the old allocation stays valid and counted.
        let moved = unsafe { RustAllocator.realloc(ptr, new_size) };
        if !moved.is_null() {
            self.used = self.used.saturating_sub(old_size);
            self.track(moved);
        }
        moved
    }

    unsafe fn usable_size(ptr: *mut u8) -> usize {
        // SAFETY: the caller passes a pointer this allocator returned.
        unsafe { RustAllocator::usable_size(ptr) }
    }
}

/// An interpreter with limits applied.
pub struct Session {
    // Field order: the context is dropped before its runtime.
    pub context: Context,
    _runtime: Runtime,
    breach: Rc<Breach>,
}

impl Session {
    /// A session bounded by `limits`, with its deadline starting now.
    pub fn new(limits: &ScriptLimits) -> Result<Self, ScriptFailure> {
        let invalid = |error: rquickjs::Error| {
            ScriptFailure::new(
                ScriptFailureKind::Invalid,
                format!("cannot start QuickJS: {error}"),
            )
        };
        let breach = Rc::new(Breach::default());
        let runtime = Runtime::new_with_alloc(LimitedAllocator {
            limit: limits.max_memory_bytes,
            used: 0,
            breach: Rc::clone(&breach),
        })
        .map_err(invalid)?;
        runtime.set_max_stack_size(limits.max_stack_bytes);
        let deadline = Instant::now() + limits.max_execution;
        let watched = Rc::clone(&breach);
        runtime.set_interrupt_handler(Some(Box::new(move || {
            if Instant::now() >= deadline {
                watched.record(ScriptFailureKind::TimeLimit);
            }
            watched.get().is_some()
        })));
        let context = Context::custom::<Intrinsics>(&runtime).map_err(invalid)?;
        Ok(Self {
            context,
            _runtime: runtime,
            breach,
        })
    }

    /// The limit this session breached, if any. Once breached, the execution fails with it
    /// however it ended.
    pub fn breached(&self) -> Option<ScriptFailure> {
        self.breach.get().map(|kind| {
            let message = match kind {
                ScriptFailureKind::MemoryLimit => "the script used more than its memory limit",
                _ => "the script ran past its time limit",
            };
            ScriptFailure::new(kind, message)
        })
    }

    /// How a failed evaluation should be reported: the breached limit when there is one,
    /// otherwise `kind` with the exception's text.
    pub fn failure(&self, kind: ScriptFailureKind, text: String) -> ScriptFailure {
        self.breached()
            .unwrap_or_else(|| ScriptFailure::new(kind, text))
    }
}

/// The text of the pending exception.
pub fn exception_text(ctx: &Ctx<'_>, error: &rquickjs::Error) -> String {
    if !matches!(error, rquickjs::Error::Exception) {
        return error.to_string();
    }
    value_text(&ctx.catch())
}

/// A thrown value as text: name, message and the top of the stack.
pub fn value_text(value: &Value<'_>) -> String {
    if let Some(object) = value.as_object() {
        let message: String = object.get("message").unwrap_or_default();
        let name: String = object.get("name").unwrap_or_default();
        let stack: String = object.get("stack").unwrap_or_default();
        if !message.is_empty() || !name.is_empty() {
            let head = format!("{name}: {message}");
            let stack: Vec<&str> = stack.lines().take(8).collect();
            return if stack.is_empty() {
                head
            } else {
                format!("{head}\n{}", stack.join("\n"))
            };
        }
    }
    value
        .as_string()
        .and_then(|text| text.to_string().ok())
        .unwrap_or_else(|| format!("{value:?}"))
}

fn reply<T: Serialize>(result: Result<T, ScriptCallError>) -> String {
    match result {
        Ok(value) => json!({ "ok": value }).to_string(),
        Err(error) => json!({ "err": error }).to_string(),
    }
}

fn unavailable() -> ScriptCallError {
    ScriptCallError::new(
        "unavailable",
        "wf calls run only inside the entry point, not at module scope",
    )
}

fn parse_json(text: &str) -> Result<serde_json::Value, ScriptCallError> {
    serde_json::from_str(text)
        .map_err(|error| ScriptCallError::new("invalid_call", format!("not JSON: {error}")))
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

fn awaited(result: Result<Awaited, ScriptCallError>) -> String {
    match result {
        Ok(Awaited::Ready(value)) => json!({ "s": "ready", "v": value }),
        Ok(Awaited::Failed(error)) => json!({ "s": "failed", "e": error }),
        Ok(Awaited::Pending) => json!({ "s": "pending" }),
        Err(error) => json!({ "s": "error", "e": error }),
    }
    .to_string()
}

/// Install the natives the prelude binds `wf` to. Without a context, as at module scope during a
/// load, `log`, `enter` and `leave` do nothing and every other call fails as unavailable.
#[allow(clippy::too_many_lines)]
fn natives<'js>(ctx: &Ctx<'js>, context: Option<&ScriptContext>) -> rquickjs::Result<Object<'js>> {
    let object = Object::new(ctx.clone())?;
    let with = |context: Option<&ScriptContext>| context.cloned();

    let bound = with(context);
    object.set(
        "spawn",
        Function::new(ctx.clone(), move |request: String| {
            reply(bound.as_ref().ok_or_else(unavailable).and_then(|context| {
                context
                    .spawn_value(parse_json(&request)?)
                    .map(|handle| handle.0)
            }))
        })?,
    )?;
    let bound = with(context);
    object.set(
        "join",
        Function::new(ctx.clone(), move |handles: String, how: String| {
            reply(bound.as_ref().ok_or_else(unavailable).and_then(|context| {
                let handles: Vec<Handle> = serde_json::from_str(&handles).map_err(|error| {
                    ScriptCallError::new("invalid_call", format!("not handles: {error}"))
                })?;
                context
                    .join(&handles, join_of(&how)?)
                    .map(|handle| handle.0)
            }))
        })?,
    )?;
    let bound = with(context);
    object.set(
        "value",
        Function::new(ctx.clone(), move |value: String| {
            reply(
                bound
                    .as_ref()
                    .ok_or_else(unavailable)
                    .and_then(|context| Ok(context.value(parse_json(&value)?).0)),
            )
        })?,
    )?;
    let bound = with(context);
    object.set(
        "await",
        Function::new(ctx.clone(), move |handle: u32| {
            awaited(
                bound
                    .as_ref()
                    .ok_or_else(unavailable)
                    .and_then(|context| context.await_handle(Handle(handle))),
            )
        })?,
    )?;
    let bound = with(context);
    object.set(
        "now",
        Function::new(ctx.clone(), move |key: Option<String>| {
            reply(
                bound
                    .as_ref()
                    .ok_or_else(unavailable)
                    .and_then(|context| context.now(key.as_deref())),
            )
        })?,
    )?;
    let bound = with(context);
    object.set(
        "log",
        Function::new(ctx.clone(), move |level: String, message: String| {
            if let Some(context) = &bound {
                context.log(level_of(&level), message);
            }
        })?,
    )?;
    let bound = with(context);
    object.set(
        "docGet",
        Function::new(ctx.clone(), move |id: String| {
            reply(
                bound
                    .as_ref()
                    .ok_or_else(unavailable)
                    .and_then(|context| context.document(&id)),
            )
        })?,
    )?;
    let bound = with(context);
    object.set(
        "docSet",
        Function::new(ctx.clone(), move |id: String, value: String| {
            reply(
                bound
                    .as_ref()
                    .ok_or_else(unavailable)
                    .and_then(|context| context.set_document(&id, parse_json(&value)?)),
            )
        })?,
    )?;
    let bound = with(context);
    object.set(
        "openScope",
        Function::new(ctx.clone(), move |key: Option<String>| {
            reply(
                bound
                    .as_ref()
                    .ok_or_else(unavailable)
                    .and_then(|context| context.open_scope(key.as_deref())),
            )
        })?,
    )?;
    let bound = with(context);
    object.set(
        "enter",
        Function::new(ctx.clone(), move |scope: String, index: u32| {
            if let Some(context) = &bound {
                context.enter_scope(&scope, index as usize);
            }
        })?,
    )?;
    let bound = with(context);
    object.set(
        "leave",
        Function::new(ctx.clone(), move || {
            if let Some(context) = &bound {
                context.leave_scope();
            }
        })?,
    )?;
    let bound = with(context);
    object.set(
        "input",
        Function::new(ctx.clone(), move || {
            reply(
                bound
                    .as_ref()
                    .ok_or_else(unavailable)
                    .map(ScriptContext::input),
            )
        })?,
    )?;
    let bound = with(context);
    object.set(
        "params",
        Function::new(ctx.clone(), move || {
            reply(
                bound
                    .as_ref()
                    .ok_or_else(unavailable)
                    .map(ScriptContext::params),
            )
        })?,
    )?;
    Ok(object)
}

/// Install `wf` and the sandbox, returning the function that runs an entry point.
pub fn install<'js>(
    ctx: &Ctx<'js>,
    context: Option<&ScriptContext>,
) -> rquickjs::Result<Function<'js>> {
    ctx.globals().set("__wf", natives(ctx, context)?)?;
    ctx.eval::<Function, _>(PRELUDE)
}

/// Declare and evaluate the module `code` named `name`, running its top-level code.
pub fn evaluate<'js>(
    ctx: &Ctx<'js>,
    name: &str,
    code: &str,
) -> rquickjs::Result<Module<'js, rquickjs::module::Evaluated>> {
    let (module, promise) = Module::declare(ctx.clone(), name, code)?.eval()?;
    drain(ctx)?;
    match promise.result::<Value>() {
        Some(Ok(_)) => Ok(module),
        Some(Err(error)) => Err(error),
        None => Err(rquickjs::Error::new_from_js_message(
            "module",
            "evaluated module",
            "the module's top-level code awaits something that never settles",
        )),
    }
}

/// Run queued jobs until none is left. A job that throws past its promise, which only an
/// interrupt or an engine failure does, is rethrown.
pub fn drain(ctx: &Ctx<'_>) -> rquickjs::Result<()> {
    ctx.drain_jobs()
        .map_err(|error| match error.into_value(ctx) {
            Ok(value) => ctx.throw(value),
            Err(error) => error,
        })
}
