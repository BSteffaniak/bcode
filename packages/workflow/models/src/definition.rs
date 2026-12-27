//! The canonical, format-neutral definition model.
//!
//! TOML, YAML, TS and Lua are representations of this data. Field names are stable
//! `snake_case`, enums are tagged, and optional fields are omitted when empty, so a definition
//! round-trips through TOML, YAML and JSON unchanged, except that TOML cannot hold a `null`.
//!
//! Expressions are CEL source text. They are bounded and deterministic over `input`, `params`,
//! `steps.<key>.output`, `item`, `index`, `iteration` and `previous`. A loop's `until` also sees
//! `output`, and a trigger binding's mappings see `event` and `trigger`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{AdmissionLimits, EffectClass, JoinPolicy, RetryPolicy, ScriptOutline};

/// A CEL expression, stored as source text.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Expr(pub String);

impl Expr {
    /// Wrap expression source.
    #[must_use]
    pub fn new(source: impl Into<String>) -> Self {
        Self(source.into())
    }

    /// The expression source.
    #[must_use]
    pub fn source(&self) -> &str {
        &self.0
    }
}

impl From<&str> for Expr {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl From<String> for Expr {
    fn from(value: String) -> Self {
        Self(value)
    }
}

/// A JSON Schema value, declared by the BPDL `workflow-model` (task records and gates carry
/// one).
pub use crate::bpdl::workflow_model::Schema;

/// A canonical workflow definition. Its identity is `(name, content hash)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workflow {
    /// The definition's name.
    pub name: String,
    /// Author-facing version label. The content hash, not this label, is the identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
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
    /// The steps.
    #[serde(default)]
    pub steps: Vec<Step>,
    /// The run's output; `null` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_from: Option<Expr>,
    /// Execution policy.
    #[serde(default, skip_serializing_if = "WorkflowPolicy::is_default")]
    pub policy: WorkflowPolicy,
    /// Triggers that start this workflow.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub triggers: Vec<TriggerBinding>,
}

impl Workflow {
    /// A definition with a name and steps and nothing else.
    #[must_use]
    pub fn new(name: impl Into<String>, steps: Vec<Step>) -> Self {
        Self {
            name: name.into(),
            version: None,
            description: None,
            input: None,
            output: None,
            params: None,
            steps,
            output_from: None,
            policy: WorkflowPolicy::default(),
            triggers: Vec::new(),
        }
    }

    /// Set the output expression.
    #[must_use]
    pub fn with_output_from(mut self, expr: impl Into<Expr>) -> Self {
        self.output_from = Some(expr.into());
        self
    }

    /// The steps and output expression as a block.
    #[must_use]
    pub fn block(&self) -> Block {
        Block {
            steps: self.steps.clone(),
            output_from: self.output_from.clone(),
        }
    }
}

/// A definition's execution policy.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WorkflowPolicy {
    /// Admission limits.
    #[serde(default, skip_serializing_if = "is_default_limits")]
    pub limits: AdmissionLimits,
    /// The named concurrency pool. It is unlimited unless the engine sets its limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<String>,
    /// Scheduling priority; higher first.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub priority: i32,
    /// A permission profile. Nothing enforces one yet, so a definition that names one is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<String>,
    /// Default retry policy for steps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryPolicy>,
}

impl WorkflowPolicy {
    /// Whether every field holds its default.
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

fn is_default_limits(limits: &AdmissionLimits) -> bool {
    *limits == AdmissionLimits::default()
}

#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_zero(value: &i32) -> bool {
    *value == 0
}

/// A binding of a trigger kind to this workflow.
///
/// The binding's identity is the workflow it starts plus its [`name`](Self::name), never where
/// the definition file lives, so its durable cursor survives moves and redeployments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerBinding {
    /// The binding's name, unique within the workflow. Defaults to the kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The trigger kind, such as `cron` or `signal`.
    pub kind: String,
    /// Trigger-owned configuration.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub config: Value,
    /// Maps the trigger's event to the run input; the event payload itself when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Expr>,
    /// Maps the trigger's event to the run parameters; `null` when absent. Lets several
    /// bindings start one template with different parameters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Expr>,
    /// Maps the trigger's event to the directory the run works in, an absolute path, such as
    /// the repository a `git.commit` event names. Runs a trigger starts have none otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_directory: Option<Expr>,
}

impl TriggerBinding {
    /// An unnamed binding of `kind` with `config`.
    #[must_use]
    pub fn new(kind: impl Into<String>, config: Value) -> Self {
        Self {
            name: None,
            kind: kind.into(),
            config,
            input: None,
            params: None,
            working_directory: None,
        }
    }

    /// Set the binding's name.
    #[must_use]
    pub fn named(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Set the input mapping.
    #[must_use]
    pub fn with_input(mut self, input: impl Into<Expr>) -> Self {
        self.input = Some(input.into());
        self
    }

    /// Set the parameters mapping.
    #[must_use]
    pub fn with_params(mut self, params: impl Into<Expr>) -> Self {
        self.params = Some(params.into());
        self
    }

    /// Set the working directory mapping.
    #[must_use]
    pub fn with_working_directory(mut self, working_directory: impl Into<Expr>) -> Self {
        self.working_directory = Some(working_directory.into());
        self
    }

    /// The binding's effective name: its `name`, or its kind when unnamed.
    #[must_use]
    pub fn binding_name(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.kind)
    }
}

/// Maps a step to data partitions. Reserved for partitioned pipelines: the engine records the
/// partition key on the step's task and its output, but does not fan out by it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartitionMapping {
    /// Evaluates to the step's partition key.
    pub key: Expr,
}

/// One step of a definition. Every step that is not skipped becomes a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    /// The step's key, unique within its block.
    pub key: String,
    /// What the step does.
    #[serde(flatten)]
    pub kind: StepKind,
    /// Keys of steps in the same block that must complete first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<String>,
    /// Skip the step unless this holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<Expr>,
    /// The step's input; `null` when absent. A `map` or `loop` body sees a set one as `input`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Expr>,
    /// Schema of the step's output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Schema>,
    /// Retry policy for transient failures.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryPolicy>,
    /// Maximum time the step may take, in milliseconds. For `wait` steps, the wait's deadline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Overrides the step kind's effect class.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<EffectClass>,
    /// Partition mapping.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partition: Option<PartitionMapping>,
}

/// Characters a step key may not contain, because step paths embed keys.
pub const RESERVED_STEP_KEY_CHARACTERS: [char; 4] = ['/', '[', ']', '#'];

/// Why `key` cannot be a step key, if it cannot: it is empty, contains one of
/// [`RESERVED_STEP_KEY_CHARACTERS`], or contains whitespace.
#[must_use]
pub fn step_key_problem(key: &str) -> Option<String> {
    if key.is_empty() {
        return Some("step keys must not be empty".into());
    }
    if key.contains(RESERVED_STEP_KEY_CHARACTERS) {
        return Some(format!("step key {key:?} must not contain any of / [ ] #"));
    }
    if key.chars().any(char::is_whitespace) {
        return Some(format!("step key {key:?} must not contain whitespace"));
    }
    None
}

impl Step {
    /// A step with a key and kind and nothing else.
    #[must_use]
    pub const fn new(key: String, kind: StepKind) -> Self {
        Self {
            key,
            kind,
            needs: Vec::new(),
            when: None,
            input: None,
            output: None,
            retry: None,
            timeout_ms: None,
            effect: None,
            partition: None,
        }
    }

    /// Set the dependencies.
    #[must_use]
    pub fn with_needs<I, S>(mut self, needs: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.needs = needs.into_iter().map(Into::into).collect();
        self
    }

    /// Set the input expression.
    #[must_use]
    pub fn with_input(mut self, expr: impl Into<Expr>) -> Self {
        self.input = Some(expr.into());
        self
    }

    /// Set the guard expression.
    #[must_use]
    pub fn with_when(mut self, expr: impl Into<Expr>) -> Self {
        self.when = Some(expr.into());
        self
    }

    /// Set the retry policy.
    #[must_use]
    pub const fn with_retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = Some(retry);
        self
    }

    /// Set the timeout.
    #[must_use]
    pub const fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

    /// Override the effect class.
    #[must_use]
    pub const fn with_effect(mut self, effect: EffectClass) -> Self {
        self.effect = Some(effect);
        self
    }
}

/// The built-in step kinds plus plugin-contributed steps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StepKind {
    /// A child bcode session.
    Agent(AgentStep),
    /// A child workflow run pinned to its exact identity.
    Call(CallStep),
    /// Fan out a body over a list.
    Map(MapStep),
    /// Repeat a body until an expression holds or a maximum is reached.
    Loop(LoopStep),
    /// Sleep until a typed signal arrives or the step's timeout expires.
    Wait(WaitStep),
    /// Wait until a time or for a duration.
    Sleep(SleepStep),
    /// A TS or Lua entry point in a runtime plugin.
    Script(ScriptStep),
    /// A plugin-contributed step.
    Plugin(PluginStep),
}

impl StepKind {
    /// The kind's stable name.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Agent(_) => "agent",
            Self::Call(_) => "call",
            Self::Map(_) => "map",
            Self::Loop(_) => "loop",
            Self::Wait(_) => "wait",
            Self::Sleep(_) => "sleep",
            Self::Script(_) => "script",
            Self::Plugin(_) => "plugin",
        }
    }
}

/// How an agent step's session relates to its caller's context.
///
/// `fork` and `shared` fail in a run without a session, such as one that a `call` step or a
/// trigger started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentContext {
    /// A new session.
    #[default]
    Fresh,
    /// A fork of the calling session.
    Fork,
    /// The calling session itself.
    Shared,
}

/// What an agent step produces.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentResponse {
    /// An object holding the final `text`, the `session_id` and the `turn_id`.
    #[default]
    Text,
    /// Structured output matching a schema, with bounded correction.
    Schema {
        /// The schema.
        schema: Schema,
        /// Maximum correction rounds; 2 when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_corrections: Option<u32>,
    },
    /// The model fills one field and the host keeps the rest.
    Contribute {
        /// The field.
        field: String,
    },
}

/// Tool allow and deny lists.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ToolPolicy {
    /// Tools allowed; all when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<String>,
    /// Tools denied. Agent sessions take an allow list only, so validation rejects an agent step
    /// that lists any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deny: Vec<String>,
}

/// An agent step.
///
/// It fails in a run without a working directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentStep {
    /// The prompt.
    pub prompt: String,
    /// The agent profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// The model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Tool policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<ToolPolicy>,
    /// Session context.
    #[serde(default)]
    pub context: AgentContext,
    /// What the agent produces.
    #[serde(default)]
    pub response: AgentResponse,
}

/// A `call` step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallStep {
    /// The called definition's name.
    pub workflow: String,
    /// The called definition's content hash. When absent, the name is resolved once and the
    /// result is pinned on the step's task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    /// The called run's parameters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Expr>,
}

/// What a `map` or `loop` step repeats.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Body {
    /// One step.
    Step(Box<Step>),
    /// An inline sub-workflow.
    Block(Block),
}

/// An inline group of steps with its own output.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Block {
    /// The steps.
    #[serde(default)]
    pub steps: Vec<Step>,
    /// The block's output; `null` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_from: Option<Expr>,
}

/// A `map` step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapStep {
    /// Evaluates to the list to fan out over.
    pub over: Expr,
    /// What runs per element. It sees `item` and `index`.
    pub body: Body,
    /// When the fan-out settles and what it outputs: `all_settled` completes with every element's
    /// outcome even when elements fail, `fail_fast` with every output, and `any` with the first
    /// completed output.
    #[serde(default)]
    pub join: JoinPolicy,
    /// Maximum elements running at once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<u32>,
}

/// What a loop does when it reaches its maximum without its condition holding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Exhaustion {
    /// Fail with `loop_exhausted`.
    #[default]
    Fail,
    /// Complete with the last iteration's output.
    Emit,
}

/// A `loop` step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoopStep {
    /// What runs per iteration. It sees `iteration` and `previous`.
    pub body: Body,
    /// Stop once this holds. It sees `output`, `iteration` and `previous`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<Expr>,
    /// Maximum iterations; no maximum when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<u32>,
    /// Behavior when `max` is reached.
    #[serde(default)]
    pub on_exhausted: Exhaustion,
}

/// What a `wait` step does when its deadline passes first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeoutBehavior {
    /// Fail with `timeout`.
    #[default]
    Fail,
    /// Complete with `null`.
    Complete,
}

/// A `wait` step: a gate on a typed signal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitStep {
    /// The signal's name.
    pub signal: String,
    /// Evaluates to the wait's key; the step's path, such as `review/gate`, when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_key: Option<Expr>,
    /// Schema of the signal value. Validation requires it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<Schema>,
    /// Evaluates to the text shown to whoever answers the gate, such as a question.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<Expr>,
    /// Behavior when the step's timeout passes first.
    #[serde(default)]
    pub on_timeout: TimeoutBehavior,
}

/// A `sleep` step. Exactly one of `duration_ms` and `until` is expected.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SleepStep {
    /// Sleep for this long, in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Evaluates to the epoch milliseconds to sleep until.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<Expr>,
}

/// A `script` step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptStep {
    /// The runtime's language, such as `js` or `lua`.
    pub runtime: String,
    /// The script's file name, relative to the definition that names it.
    pub entry: String,
    /// The script's source. Discovery fills it from `entry`, so the definition's content hash
    /// pins the code a run executes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// The children the script declares, for previews.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outline: Option<ScriptOutline>,
}

impl ScriptStep {
    /// A script step running `entry` in `runtime`, without inline source.
    #[must_use]
    pub fn new(runtime: impl Into<String>, entry: impl Into<String>) -> Self {
        Self {
            runtime: runtime.into(),
            entry: entry.into(),
            source: None,
            outline: None,
        }
    }

    /// Set the inline source.
    #[must_use]
    pub fn with_source(mut self, source: impl Into<String>) -> Self {
        self.source = Some(source.into());
        self
    }
}

/// A plugin-contributed step, executed by the task kind named `<plugin>.<op>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginStep {
    /// The namespace the kind is declared under, such as `shell`; not the plugin's id.
    pub plugin: String,
    /// The operation.
    pub op: String,
    /// The step kind's version, as its plugin declares it.
    pub version: u32,
    /// Static configuration.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub config: Value,
}

impl PluginStep {
    /// The task kind that executes this step.
    #[must_use]
    pub fn task_kind(&self) -> String {
        format!("{}.{}", self.plugin, self.op)
    }
}
