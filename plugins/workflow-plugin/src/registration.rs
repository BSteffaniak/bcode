//! What the hosted engine can run: task kinds, script runtimes and trigger kinds.
//!
//! [`collect_registrations`] is the one place they are assembled. It starts from
//! [`base_registry`] (the engine's control-flow kinds plus the `agent` step) and
//! [`base_triggers`] (`manual`, `cron` and `signal`), adds the in-process step kinds linked
//! into this build while their plugins are enabled, and hands the rest to
//! [`bcode_workflow::collect_contributions`]: step and trigger kinds served by enabled plugins
//! through `bcode.workflow-step/v1` and `bcode.workflow-trigger/v1`, and the linked script
//! runtimes, each running only while its plugin is enabled.
//!
//! In-process steps exist because the step contract carries one request and one answer per
//! phase: it has no way to stop the plugin's work when a task is aborted, nor the run's working
//! directory. A step that runs a long, abortable process in the run's directory (`shell.exec`)
//! is linked in instead, and its plugin's enablement decides whether it is registered.

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use bcode_workflow::models::{Diagnostic, EffectClass, TaskError, Template};
use bcode_workflow::plugin::ContributionOptions;
use bcode_workflow::{
    LinkedRuntime, PhaseResult, PluginServices, ScriptRuntimes, TaskKind, TaskRegistry,
    TaskRuntime, TriggerKinds, WorkflowContributions, collect_contributions,
};

use crate::agent::AgentKind;
use crate::agent::sessions::AgentSessions;

/// The diagnostic and failure code of a linked step whose plugin is disabled.
pub const STEP_DISABLED: &str = "step_disabled";

/// The kinds, runtimes and triggers an engine is built with, and what was left out.
pub struct Registrations {
    registry: TaskRegistry,
    runtimes: ScriptRuntimes,
    triggers: TriggerKinds,
    templates: Vec<Template>,
    diagnostics: Vec<Diagnostic>,
}

impl std::fmt::Debug for Registrations {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Registrations")
            .field("diagnostics", &self.diagnostics)
            .finish_non_exhaustive()
    }
}

impl Registrations {
    /// Registrations from what [`collect_contributions`] returned. The registry already holds
    /// the `bcode.script` kind over the runtimes.
    #[must_use]
    pub fn from_contributions(contributions: WorkflowContributions) -> Self {
        Self {
            registry: contributions.registry,
            runtimes: contributions.runtimes,
            triggers: contributions.triggers,
            templates: contributions.templates,
            diagnostics: contributions.diagnostics,
        }
    }

    /// Add `diagnostics` to the ones reported.
    #[must_use]
    pub fn with_diagnostics(mut self, diagnostics: impl IntoIterator<Item = Diagnostic>) -> Self {
        self.diagnostics.extend(diagnostics);
        self
    }

    /// The script runtimes, for discovery.
    #[must_use]
    pub const fn runtimes(&self) -> &ScriptRuntimes {
        &self.runtimes
    }

    /// The trigger kinds.
    #[must_use]
    pub const fn triggers(&self) -> &TriggerKinds {
        &self.triggers
    }

    /// Everything skipped or disabled, and why.
    #[must_use]
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    /// The templates enabled plugins contribute, for discovery.
    #[must_use]
    pub fn templates(&self) -> &[Template] {
        &self.templates
    }

    /// Split into the registry, runtimes and trigger kinds an engine is built with, and the
    /// diagnostics.
    #[must_use]
    pub fn into_parts(self) -> (TaskRegistry, ScriptRuntimes, TriggerKinds, Vec<Diagnostic>) {
        (
            self.registry,
            self.runtimes,
            self.triggers,
            self.diagnostics,
        )
    }
}

/// The engine's built-in kinds plus the `agent` step over `sessions`.
#[must_use]
pub fn base_registry(sessions: Arc<dyn AgentSessions>) -> TaskRegistry {
    let mut registry = TaskRegistry::with_builtins();
    registry.register(Arc::new(AgentKind::new(sessions)));
    registry
}

/// The built-in trigger kinds: `manual`, `cron` and `signal`.
#[must_use]
pub fn base_triggers() -> TriggerKinds {
    TriggerKinds::with_builtins()
}

/// A step kind linked into the host's build, registered while its plugin is enabled.
#[derive(Clone)]
pub struct LinkedStep {
    /// The plugin whose enablement gates the kind.
    pub plugin_id: String,
    /// The kind.
    pub kind: Arc<dyn TaskKind>,
}

impl std::fmt::Debug for LinkedStep {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LinkedStep")
            .field("plugin_id", &self.plugin_id)
            .field("kind", &self.kind.name())
            .finish()
    }
}

impl LinkedStep {
    /// `kind`, gated on `plugin_id`.
    #[must_use]
    pub fn new(plugin_id: impl Into<String>, kind: Arc<dyn TaskKind>) -> Self {
        Self {
            plugin_id: plugin_id.into(),
            kind,
        }
    }
}

/// Takes a linked step's name while its plugin is disabled, so its tasks fail with
/// [`STEP_DISABLED`] and a message naming the plugin instead of waiting for a kind that never
/// comes.
#[derive(Clone)]
pub struct DisabledStep {
    kind: Arc<dyn TaskKind>,
    plugin_id: String,
}

impl std::fmt::Debug for DisabledStep {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DisabledStep")
            .field("kind", &self.kind.name())
            .field("plugin_id", &self.plugin_id)
            .finish()
    }
}

impl DisabledStep {
    /// A stand-in for `kind`, whose plugin `plugin_id` is disabled.
    #[must_use]
    pub fn new(kind: Arc<dyn TaskKind>, plugin_id: impl Into<String>) -> Self {
        Self {
            kind,
            plugin_id: plugin_id.into(),
        }
    }

    /// Why tasks of the kind cannot run.
    #[must_use]
    pub fn message(&self) -> String {
        format!(
            "the {} step is disabled: plugin {} is disabled",
            self.kind.name(),
            self.plugin_id
        )
    }
}

#[async_trait]
impl TaskKind for DisabledStep {
    fn name(&self) -> &str {
        self.kind.name()
    }

    fn version(&self) -> u32 {
        self.kind.version()
    }

    fn effect(&self) -> EffectClass {
        self.kind.effect()
    }

    async fn run_phase(&self, _runtime: &mut TaskRuntime) -> PhaseResult {
        Err(TaskError::terminal(STEP_DISABLED, self.message()).into())
    }
}

/// The step kinds linked into this build: `shell.exec`, gated on the shell plugin, when
/// compiled in.
#[must_use]
pub fn linked_steps() -> Vec<LinkedStep> {
    vec![
        #[cfg(feature = "shell-step")]
        LinkedStep::new(
            bcode_shell_plugin::workflow_step::PLUGIN_ID,
            bcode_shell_plugin::workflow_step::exec_kind(),
        ),
    ]
}

/// The script runtimes linked into this build: JavaScript and Lua, each when compiled in.
#[must_use]
pub fn linked_runtimes() -> Vec<LinkedRuntime> {
    vec![
        #[cfg(feature = "js-runtime")]
        bcode_workflow_js_plugin::linked_runtime(),
        #[cfg(feature = "lua-runtime")]
        bcode_workflow_lua_plugin::linked_runtime(),
    ]
}

/// Collect what the engine runs.
///
/// That is [`base_registry`] and [`base_triggers`], each of `steps` whose plugin is in
/// `enabled_plugins` (a [`DisabledStep`] and a [`STEP_DISABLED`] diagnostic otherwise), and
/// everything [`collect_contributions`] gathers from `services` and `runtimes`.
pub async fn collect_registrations(
    services: &Arc<dyn PluginServices>,
    enabled_plugins: &BTreeSet<String>,
    sessions: Arc<dyn AgentSessions>,
    steps: &[LinkedStep],
    runtimes: &[LinkedRuntime],
    options: ContributionOptions,
) -> Registrations {
    let mut registry = base_registry(sessions);
    let mut diagnostics = Vec::new();
    for step in steps {
        if enabled_plugins.contains(&step.plugin_id) {
            registry.register(Arc::clone(&step.kind));
        } else {
            let disabled = DisabledStep::new(Arc::clone(&step.kind), step.plugin_id.clone());
            diagnostics.push(Diagnostic::warning(STEP_DISABLED, disabled.message()));
            registry.register(Arc::new(disabled));
        }
    }
    let contributions =
        collect_contributions(services, runtimes, registry, base_triggers(), options).await;
    Registrations::from_contributions(contributions).with_diagnostics_first(diagnostics)
}

impl Registrations {
    /// Put `diagnostics` before the ones already reported.
    fn with_diagnostics_first(mut self, mut diagnostics: Vec<Diagnostic>) -> Self {
        diagnostics.append(&mut self.diagnostics);
        self.diagnostics = diagnostics;
        self
    }
}
