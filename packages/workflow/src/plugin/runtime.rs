//! A stand-in for a script runtime whose plugin is disabled or unavailable.

use std::sync::Arc;

use bcode_workflow_models::Diagnostic;

use crate::script::{
    ScriptContext, ScriptFailure, ScriptFailureKind, ScriptLimits, ScriptModule, ScriptResult,
    ScriptRuntime, ScriptSource,
};

/// The diagnostic code for scripts whose runtime plugin is disabled or unavailable.
pub const RUNTIME_DISABLED: &str = "runtime_disabled";

/// Takes a runtime's language and extensions while its plugin is disabled, so scripts in the
/// language are still found and report why they cannot run instead of being ignored.
///
/// Loading fails with a [`RUNTIME_DISABLED`] diagnostic naming the plugin, so discovery lists
/// the files as invalid and a `script` step in the language fails with that message.
#[derive(Clone)]
pub struct DisabledRuntime {
    runtime: Arc<dyn ScriptRuntime>,
    plugin_id: String,
    reason: String,
}

impl std::fmt::Debug for DisabledRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DisabledRuntime")
            .field("language", &self.runtime.language())
            .field("plugin_id", &self.plugin_id)
            .field("reason", &self.reason)
            .finish()
    }
}

impl DisabledRuntime {
    /// A stand-in for `runtime`, provided by `plugin_id`, which cannot be used because of
    /// `reason` (such as "is disabled"). `runtime` is only asked for its language and
    /// extensions.
    #[must_use]
    pub fn new(
        runtime: Arc<dyn ScriptRuntime>,
        plugin_id: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            runtime,
            plugin_id: plugin_id.into(),
            reason: reason.into(),
        }
    }

    /// Why scripts in the language cannot run.
    #[must_use]
    pub fn message(&self) -> String {
        format!(
            "the {} script runtime is disabled: plugin {} {}",
            self.runtime.language(),
            self.plugin_id,
            self.reason
        )
    }
}

impl ScriptRuntime for DisabledRuntime {
    fn language(&self) -> &str {
        self.runtime.language()
    }

    fn extensions(&self) -> &[&str] {
        self.runtime.extensions()
    }

    fn load(
        &self,
        _source: &ScriptSource,
        _limits: &ScriptLimits,
    ) -> Result<ScriptModule, Vec<Diagnostic>> {
        Err(vec![Diagnostic::error(RUNTIME_DISABLED, self.message())])
    }

    fn run(&self, _module: &ScriptModule, _context: ScriptContext) -> ScriptResult {
        ScriptResult::Failed(ScriptFailure::new(
            ScriptFailureKind::Invalid,
            self.message(),
        ))
    }
}

/// What a runtime plugin answers to `describe` on `bcode.workflow-runtime/v1`, for `runtime`.
#[must_use]
pub fn runtime_description(
    runtime: &dyn ScriptRuntime,
    version: Option<String>,
) -> bcode_workflow_models::contract::RuntimeDescription {
    bcode_workflow_models::contract::RuntimeDescription {
        contract_version: bcode_workflow_models::contract::CONTRACT_VERSION,
        language: runtime.language().to_owned(),
        extensions: runtime
            .extensions()
            .iter()
            .map(|extension| (*extension).to_owned())
            .collect(),
        version,
    }
}
