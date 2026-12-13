//! What the hosted engine can run: task kinds, script runtimes and trigger kinds.
//!
//! [`builtin_registrations`] is the one place they are assembled. It starts from
//! [`base_registry`] (the engine's control-flow kinds plus the `agent` step) and
//! [`base_triggers`] (`manual`, `cron` and `signal`), then adds what other bundled plugins
//! contribute. Those contributions (the `shell.exec` step, the JavaScript and Lua runtimes)
//! are linked in directly for now; a collector of plugin-contributed kinds takes the same base
//! registry and trigger kinds and yields a [`Registrations`] through
//! [`Registrations::from_parts`].

use std::sync::Arc;

use bcode_workflow::{
    ScriptKind, ScriptRuntime, ScriptRuntimes, TaskKind, TaskRegistry, TriggerError, TriggerKind,
    TriggerKinds,
};

use crate::agent::AgentKind;
use crate::agent::sessions::AgentSessions;

/// The kinds, runtimes and triggers an engine is built with.
pub struct Registrations {
    registry: TaskRegistry,
    runtimes: ScriptRuntimes,
    triggers: TriggerKinds,
}

impl std::fmt::Debug for Registrations {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Registrations")
            .finish_non_exhaustive()
    }
}

impl Registrations {
    /// Registrations from a task registry, script runtimes and trigger kinds, as a collector
    /// of plugin contributions produces them.
    #[must_use]
    pub const fn from_parts(
        registry: TaskRegistry,
        runtimes: ScriptRuntimes,
        triggers: TriggerKinds,
    ) -> Self {
        Self {
            registry,
            runtimes,
            triggers,
        }
    }

    /// Add a task kind; it replaces a registered kind with the same name.
    pub fn add_kind(&mut self, kind: Arc<dyn TaskKind>) -> &mut Self {
        self.registry.register(kind);
        self
    }

    /// Add a script runtime, keyed by its language.
    pub fn add_runtime(&mut self, runtime: Arc<dyn ScriptRuntime>) -> &mut Self {
        self.runtimes.register(runtime);
        self
    }

    /// Add a trigger kind.
    ///
    /// # Errors
    ///
    /// * [`TriggerError`] when the kind's contract version or name is unacceptable or the name
    ///   is taken.
    pub fn add_trigger(&mut self, kind: Arc<dyn TriggerKind>) -> Result<&mut Self, TriggerError> {
        self.triggers.register(kind)?;
        Ok(self)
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

    /// Split into the registry, runtimes and trigger kinds an engine is built with. The
    /// registry gains the `bcode.script` kind over the runtimes.
    #[must_use]
    pub fn into_parts(self) -> (TaskRegistry, ScriptRuntimes, TriggerKinds) {
        let mut registry = self.registry;
        registry.register(Arc::new(ScriptKind::new(self.runtimes.clone())));
        (registry, self.runtimes, self.triggers)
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

/// Everything bundled with bcode: [`base_registry`] and [`base_triggers`], plus the
/// `shell.exec` step and the JavaScript and Lua runtimes, each when compiled in.
#[must_use]
pub fn builtin_registrations(sessions: Arc<dyn AgentSessions>) -> Registrations {
    let mut registrations = Registrations::from_parts(
        base_registry(sessions),
        ScriptRuntimes::new(),
        base_triggers(),
    );
    #[cfg(feature = "shell-step")]
    registrations.add_kind(bcode_shell_plugin::workflow_step::exec_kind());
    #[cfg(feature = "js-runtime")]
    registrations.add_runtime(bcode_workflow_js_plugin::runtime());
    #[cfg(feature = "lua-runtime")]
    registrations.add_runtime(bcode_workflow_lua_plugin::runtime());
    registrations
}
