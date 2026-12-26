//! What the hosted engine can run: task kinds, script runtimes and trigger kinds.
//!
//! [`collect_registrations`] is the one place they are assembled. It starts from
//! [`base_registry`] (the engine's control-flow kinds plus the `agent` step) and
//! [`base_triggers`] (`manual`, `cron` and `signal`), and hands the rest to
//! [`bcode_workflow::collect_contributions`]: step and trigger kinds served by enabled plugins
//! through `workflow-step/v1` and `workflow-trigger/v1` (`shell.exec` among them,
//! from the shell plugin), and the linked script runtimes, each running only while its plugin
//! is enabled.

use std::sync::Arc;

use bcode_workflow::models::{Diagnostic, Template};
use bcode_workflow::plugin::ContributionOptions;
use bcode_workflow::{
    LinkedRuntime, PluginServices, ScriptRuntimes, TaskRegistry, TriggerKinds,
    WorkflowContributions, collect_contributions,
};

use crate::agent::AgentKind;
use crate::agent::sessions::AgentSessions;

/// The kinds, runtimes and triggers an engine is built with, and what was left out.
pub struct Registrations {
    registry: TaskRegistry,
    runtimes: ScriptRuntimes,
    triggers: TriggerKinds,
    templates: Vec<Template>,
    diagnostics: Vec<Diagnostic>,
    /// The daemon's plugins, for read-only questions to their owners (what a run's agents will
    /// likely ask about).
    services: Option<Arc<dyn PluginServices>>,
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
            services: None,
        }
    }

    /// Ask `services` the plugins' read-only questions.
    #[must_use]
    pub fn with_services(mut self, services: Arc<dyn PluginServices>) -> Self {
        self.services = Some(services);
        self
    }

    /// The daemon's plugins, when known.
    #[must_use]
    pub fn services(&self) -> Option<Arc<dyn PluginServices>> {
        self.services.clone()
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

    /// Everything skipped, and why. Disabled plugins are not reported.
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
    /// diagnostics. The templates and plugin services are dropped.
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

/// Collect what the engine runs: [`base_registry`] and [`base_triggers`], and everything
/// [`collect_contributions`] gathers from `services` and `runtimes`.
pub async fn collect_registrations(
    services: &Arc<dyn PluginServices>,
    sessions: Arc<dyn AgentSessions>,
    runtimes: &[LinkedRuntime],
    options: ContributionOptions,
) -> Registrations {
    let contributions = collect_contributions(
        services,
        runtimes,
        base_registry(sessions),
        base_triggers(),
        options,
    )
    .await;
    Registrations::from_contributions(contributions).with_services(Arc::clone(services))
}
