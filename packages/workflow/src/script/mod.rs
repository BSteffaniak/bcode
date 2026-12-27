//! Script workflows: the runtime boundary and the `bcode.script` task kind.
//!
//! A script is a program in a language a [`ScriptRuntime`] implements, such as JavaScript or
//! Lua. It runs as one `bcode.script` task, and its `wf.*` calls create child tasks of that task:
//! agents, plugin steps, child runs, fan-outs, signal waits and sleeps.
//!
//! **Execution model.** A script runs until it awaits a child that has not finished. The runtime
//! then abandons that execution, the task commits a durable wait on the children it was
//! awaiting, and no thread is held while it waits. When they settle, the script runs again
//! **from the top**. Every child call has a key, either one the script passes or the call's
//! position among the unkeyed calls of its scope, and a call whose key already has a child
//! attaches to it, taking its outcome if it has finished, instead of creating another. A rerun
//! after a crash is the same: it reattaches by key.
//!
//! When the script ends, its unfinished children are aborted, and those its last execution
//! started never run. A script must await every child whose work it needs.
//!
//! A rerun must make the same `wf.*` calls in the same order up to the point it previously
//! reached. A call whose key names a child created for a different request fails the script
//! with `script_call_mismatch`. Calls in concurrently running branches must pass explicit
//! keys, because their interleaving can change as children finish: once an execution has
//! awaited unfinished children, an unkeyed call fails it with `script_unkeyed_call`.
//!
//! Effects outside the `wf.*` API are the author's responsibility: a script reruns from the
//! top, so anything else it does happens again. Runtimes expose no filesystem, network,
//! process, ambient time or randomness; [`ScriptContext::now`] is the engine clock, recorded
//! so every rerun reads the same values.
//!
//! **Boundary.** The engine embeds no language. A [`ScriptRuntime`] loads a source into a
//! [`ScriptModule`], reports its static exports (a `workflow` definition, an `outline`, `meta`
//! schemas) and runs it against a [`ScriptContext`] that mediates every `wf.*` call. Hosts
//! register runtimes in [`ScriptRuntimes`], register a [`ScriptKind`] built from them in the
//! task registry, and pass the same runtimes to discovery so `*.workflow.<extension>` files are
//! cataloged.

mod call;
mod context;
mod kind;
pub(crate) mod load;

#[cfg(any(test, feature = "testing"))]
pub mod conformance;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use bcode_workflow_models::{Diagnostic, Schema, ScriptOutline, WORKFLOW_FILE_INFIX};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use self::call::{ScriptCall, SpawnRequest};
pub use self::context::{Awaited, Handle, Join, LogLevel, ScriptCallError, ScriptContext};
pub use self::kind::ScriptKind;
pub use self::load::{
    MAX_EXPORT_BYTES, SCRIPT_STEP_KEY, ScriptFile, has_unresolved_scripts, load_script_file,
    resolve_script_sources, script_workflow, unlink_script_sources,
};

/// Script source text and the file name it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptSource {
    /// The file name, used in diagnostics and to pick the dialect (such as `.ts`).
    pub name: String,
    /// The source text.
    pub text: String,
}

impl ScriptSource {
    /// A source named `name`.
    #[must_use]
    pub fn new(name: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            text: text.into(),
        }
    }
}

/// Schemas and a description a script exports as `meta`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ScriptMeta {
    /// Human-readable description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Schema of the run input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Schema>,
    /// Schema of the run output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Schema>,
    /// Schema of the definition parameters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Schema>,
}

/// What a loaded script exports.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ScriptExports {
    /// A static definition exported as `workflow`. When present the file is a definition, not
    /// a script, and behaves exactly like a TOML definition.
    pub workflow: Option<Value>,
    /// The children the script declares, exported as `outline`.
    pub outline: Option<ScriptOutline>,
    /// Schemas and description, exported as `meta`.
    pub meta: ScriptMeta,
    /// Whether the module has an entry point: a default export or `main`.
    pub runnable: bool,
}

/// A loaded script: runnable code plus its static exports. Plain data, so it can be cached and
/// sent to the thread that runs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptModule {
    /// The runtime language that loaded it.
    pub language: String,
    /// The source file name.
    pub name: String,
    /// The code the runtime executes, such as JavaScript with TypeScript types stripped.
    pub code: String,
    /// The module's static exports.
    pub exports: ScriptExports,
}

/// Why a script execution failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScriptFailureKind {
    /// The script threw an error it did not catch.
    Thrown,
    /// The execution ran longer than [`ScriptLimits::max_execution`].
    TimeLimit,
    /// The execution used more than [`ScriptLimits::max_memory_bytes`].
    MemoryLimit,
    /// The script returned a value that is not JSON, or its source cannot run.
    Invalid,
}

impl ScriptFailureKind {
    /// The failure code the task fails with.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Thrown => "script_error",
            Self::TimeLimit => "script_time_limit",
            Self::MemoryLimit => "script_memory_limit",
            Self::Invalid => "script_invalid",
        }
    }
}

/// A failed script execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptFailure {
    /// What went wrong.
    pub kind: ScriptFailureKind,
    /// A description, such as the thrown error's message and stack.
    pub message: String,
}

impl ScriptFailure {
    /// A failure of `kind`.
    #[must_use]
    pub fn new(kind: ScriptFailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

/// How one execution of a script ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScriptResult {
    /// The entry point returned this value.
    Completed(Value),
    /// The script failed.
    Failed(ScriptFailure),
    /// The script awaited a child that has not finished; the execution was abandoned and will
    /// run again from the top once what it awaited settles.
    Suspended,
}

/// Bounds on script executions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScriptLimits {
    /// Longest one execution may run.
    pub max_execution: Duration,
    /// Most memory one execution's interpreter may allocate.
    pub max_memory_bytes: usize,
    /// Most native stack the interpreter may use.
    pub max_stack_bytes: usize,
    /// Most executions of one script task; each suspension adds one.
    pub max_executions: u32,
}

impl ScriptLimits {
    /// Bounds for loading scripts during catalog discovery, tighter than a run's: module scope
    /// only builds exports, so a script that needs more is broken or hostile, and discovery
    /// must stay fast and small whatever the files hold.
    #[must_use]
    pub const fn discovery() -> Self {
        Self {
            max_execution: Duration::from_millis(500),
            max_memory_bytes: 16 * 1024 * 1024,
            max_stack_bytes: 256 * 1024,
            max_executions: 1,
        }
    }
}

impl Default for ScriptLimits {
    fn default() -> Self {
        Self {
            max_execution: Duration::from_secs(10),
            max_memory_bytes: 64 * 1024 * 1024,
            max_stack_bytes: 1024 * 1024,
            max_executions: 1_000,
        }
    }
}

/// A language runtime for script workflows.
///
/// Implementations must sandbox scripts: no filesystem, network or process access, no ambient
/// time or randomness, and nothing beyond pure standard-library functions and the `wf` API
/// backed by the [`ScriptContext`]. They must enforce the [`ScriptLimits`] they are given.
pub trait ScriptRuntime: Send + Sync {
    /// The language identifier stored in `script` steps, such as `js` or `lua`.
    fn language(&self) -> &str;

    /// File extensions this runtime reads, without the dot, such as `js` and `mjs`.
    fn extensions(&self) -> &[&str];

    /// Load `source`: compile it and evaluate its module scope to read its static exports.
    /// Module scope has no `wf` API.
    ///
    /// # Errors
    ///
    /// * Diagnostics for a syntax error, an unsupported dialect, a module scope that throws or
    ///   exceeds `limits`, or exports of the wrong shape.
    fn load(
        &self,
        source: &ScriptSource,
        limits: &ScriptLimits,
    ) -> Result<ScriptModule, Vec<Diagnostic>>;

    /// The children `module` declares, for previews.
    fn outline(&self, module: &ScriptModule) -> Option<ScriptOutline> {
        module.exports.outline.clone()
    }

    /// Execute `module`'s entry point from the top, with every `wf.*` call going through
    /// `context`. Runs on a thread that may block.
    ///
    /// A runtime reports [`ScriptResult::Suspended`] once the entry point cannot finish because
    /// it awaits a child the context reports as [`Awaited::Pending`]; it must not continue the
    /// awaiting code past that point.
    fn run(&self, module: &ScriptModule, context: ScriptContext) -> ScriptResult;
}

/// The script runtimes a host provides, by language.
#[derive(Clone, Default)]
pub struct ScriptRuntimes {
    runtimes: BTreeMap<String, Arc<dyn ScriptRuntime>>,
}

impl std::fmt::Debug for ScriptRuntimes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptRuntimes")
            .field("languages", &self.runtimes.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl ScriptRuntimes {
    /// No runtimes.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Register `runtime`, replacing any runtime for the same language.
    pub fn register(&mut self, runtime: Arc<dyn ScriptRuntime>) -> &mut Self {
        self.runtimes.insert(runtime.language().to_owned(), runtime);
        self
    }

    /// Whether no runtime is registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.runtimes.is_empty()
    }

    /// The runtime for `language`.
    #[must_use]
    pub fn get(&self, language: &str) -> Option<Arc<dyn ScriptRuntime>> {
        self.runtimes.get(language).cloned()
    }

    /// The runtime reading files with `extension`, in any case.
    #[must_use]
    pub fn for_extension(&self, extension: &str) -> Option<Arc<dyn ScriptRuntime>> {
        self.runtimes
            .values()
            .find(|runtime| {
                runtime
                    .extensions()
                    .iter()
                    .any(|candidate| candidate.eq_ignore_ascii_case(extension))
            })
            .cloned()
    }

    /// The definition name and runtime of a script workflow file named
    /// `<name>.workflow.<extension>`, when a registered runtime reads `extension`.
    #[must_use]
    pub fn for_workflow_file(&self, file_name: &str) -> Option<(String, Arc<dyn ScriptRuntime>)> {
        let (stem, extension) = file_name.rsplit_once('.')?;
        let name = stem.strip_suffix(WORKFLOW_FILE_INFIX.trim_end_matches('.'))?;
        if name.is_empty() {
            return None;
        }
        Some((name.to_owned(), self.for_extension(extension)?))
    }

    /// The runtime for a script file name, by its extension.
    #[must_use]
    pub fn for_file(&self, file_name: &str) -> Option<Arc<dyn ScriptRuntime>> {
        let (_, extension) = file_name.rsplit_once('.')?;
        self.for_extension(extension)
    }
}

#[cfg(test)]
mod tests;
