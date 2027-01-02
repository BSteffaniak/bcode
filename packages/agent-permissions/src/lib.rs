#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Shared agent permission orchestration.
//!
//! This crate adapts runtime tool-permission requests to Bcode's shared agent policy evaluator
//! without making the pure `bcode_agent_policy` crate depend on runtime execution types.

use bcode_agent_policy::{
    Action, AgentConfig, AgentPermissionConfig, PermissionConfig, evaluate_tool_call,
};
use bcode_agent_profile::tool_policy_authorization_metadata;
use bcode_agent_profile::{AgentDecision, EvaluateToolCallRequest, EvaluateToolCallResponse};
use bcode_agent_runtime::{PermissionDecision, PermissionPolicy, RuntimePermissionRequest};
use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

/// Callback used to resolve `ask` decisions from the shared agent policy model.
///
/// It runs synchronously inside the async policy evaluation, so waiting in it blocks the executor
/// thread.
pub type PermissionAskCallback = Arc<
    dyn Fn(&RuntimePermissionRequest, &EvaluateToolCallResponse) -> PermissionDecision
        + Send
        + Sync,
>;

/// Runtime permission policy backed by Bcode's shared agent policy evaluator.
#[derive(Clone)]
pub struct AgentPermissionPolicy {
    config: AgentConfig,
    cwd: PathBuf,
    authorized_worktree: Option<PathBuf>,
    ask_callback: Option<PermissionAskCallback>,
}

impl fmt::Debug for AgentPermissionPolicy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AgentPermissionPolicy")
            .field("config", &self.config)
            .field("cwd", &self.cwd)
            .field("authorized_worktree", &self.authorized_worktree)
            .field("ask_callback", &self.ask_callback.is_some())
            .finish()
    }
}

impl AgentPermissionPolicy {
    /// Create a permission policy from one resolved agent configuration.
    #[must_use]
    pub fn new(config: AgentConfig) -> Self {
        Self {
            config,
            cwd: PathBuf::from("."),
            authorized_worktree: None,
            ask_callback: None,
        }
    }

    /// Create a permission policy from a multi-agent configuration and selected agent ID.
    ///
    /// An unknown `agent_id` falls back to the configured `build` agent, or to the built-in
    /// `build` agent when none is configured.
    #[must_use]
    pub fn from_permission_config(config: &AgentPermissionConfig, agent_id: &str) -> Self {
        Self::new(bcode_agent_policy::agent_config(config, agent_id))
    }

    /// Configure the workspace used by this domain policy adapter.
    ///
    /// The default is `.`, the directory of the process, against which no path counts as external,
    /// so `external_directory` never asks or denies.
    #[must_use]
    pub fn with_working_directory(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = cwd.into();
        self
    }

    /// Bind one explicitly assigned Git worktree for the session when `cwd` is the main checkout.
    ///
    /// The worktree is verified in both directions against `cwd/.git/worktrees`; other sibling
    /// worktrees remain external.
    #[must_use]
    pub fn with_authorized_worktree(mut self, worktree: impl Into<PathBuf>) -> Self {
        self.authorized_worktree = Some(worktree.into());
        self
    }

    /// Attach a callback used only when core policy returns [`AgentDecision::Ask`]. It is never
    /// called for an agent whose permissions set `refuse_instead_of_asking`.
    #[must_use]
    pub fn on_ask<F>(mut self, callback: F) -> Self
    where
        F: Fn(&RuntimePermissionRequest, &EvaluateToolCallResponse) -> PermissionDecision
            + Send
            + Sync
            + 'static,
    {
        self.ask_callback = Some(Arc::new(callback));
        self
    }

    /// Attach a pre-built ask callback, replacing any existing one; `None` removes it.
    #[must_use]
    pub fn with_ask_callback(mut self, callback: Option<PermissionAskCallback>) -> Self {
        self.ask_callback = callback;
        self
    }

    /// Return the resolved agent config used by this policy.
    #[must_use]
    pub const fn config(&self) -> &AgentConfig {
        &self.config
    }
}

impl PermissionPolicy for AgentPermissionPolicy {
    fn evaluate_tool_call<'a>(
        &'a self,
        request: &'a RuntimePermissionRequest,
    ) -> bcode_agent_runtime::RuntimeFuture<'a, PermissionDecision> {
        Box::pin(async move {
            let mut profile_request =
                runtime_permission_request_to_profile_request(request, &self.cwd)?;
            profile_request.authorized_worktree = self
                .authorized_worktree
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned());
            let policy = self.clone();
            let evaluation = off_executor(move || {
                evaluate_profile_tool_call(&policy.config, &profile_request, &policy.cwd)
            })
            .await?;
            Ok(self.runtime_decision(request, evaluation))
        })
    }

    fn readable_paths<'a>(
        &'a self,
        request: &'a RuntimePermissionRequest,
        paths: &'a [String],
    ) -> bcode_agent_runtime::RuntimeFuture<'a, Option<Vec<bool>>> {
        Box::pin(async move {
            let mut call = runtime_permission_request_to_profile_request(request, &self.cwd)?;
            call.authorized_worktree = self
                .authorized_worktree
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned());
            let (policy, paths) = (self.clone(), paths.to_vec());
            let readable = off_executor(move || {
                bcode_agent_policy::readable_paths(&policy.config, &call, &policy.cwd, &paths)
            });
            Ok(Some(readable.await?))
        })
    }
}

/// Run a decision, which reads the links of its paths, where it holds up no other task. Without
/// a Tokio runtime there is no such place, and it runs here.
async fn off_executor<T: Send + 'static>(
    decide: impl FnOnce() -> T + Send + 'static,
) -> bcode_agent_runtime::Result<T> {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return Ok(decide());
    };
    runtime.spawn_blocking(decide).await.map_err(|error| {
        bcode_agent_runtime::RuntimeError::HostExtension(format!(
            "agent policy did not run: {error}"
        ))
    })
}

impl AgentPermissionPolicy {
    fn runtime_decision(
        &self,
        request: &RuntimePermissionRequest,
        evaluation: EvaluateToolCallResponse,
    ) -> PermissionDecision {
        match evaluation.decision {
            AgentDecision::Allow => PermissionDecision::Allow,
            AgentDecision::Deny => PermissionDecision::Deny(
                evaluation
                    .reason
                    .unwrap_or_else(|| "tool call denied by agent policy".to_string()),
            ),
            AgentDecision::Ask => {
                if let Some(callback) = self.ask_callback.as_ref() {
                    callback(request, &evaluation)
                } else {
                    PermissionDecision::Ask(evaluation.reason.unwrap_or_else(|| {
                        "tool call requires permission but no ask handler is configured".to_string()
                    }))
                }
            }
        }
    }
}

/// Convert owner-produced authorization facts into the shared agent-profile policy request.
///
/// The owner's compatibility aliases and capabilities are dropped, so tool rules that name them
/// do not match.
///
/// # Errors
///
/// Returns an error when the tool owner omitted, duplicated, or malformed the standard policy
/// authorization fact, or when its identity does not match the correlated runtime call.
pub fn runtime_permission_request_to_profile_request(
    request: &RuntimePermissionRequest,
    cwd: &std::path::Path,
) -> bcode_agent_runtime::Result<EvaluateToolCallRequest> {
    let metadata = tool_policy_authorization_metadata(&request.facts, &request.call.name)
        .map_err(bcode_agent_runtime::RuntimeError::HostExtension)?;
    let aliases = std::iter::once(request.call.name.clone())
        .chain(metadata.permission_category.iter().cloned())
        .chain(metadata.aliases)
        .collect();
    Ok(EvaluateToolCallRequest {
        client_profile: None,
        claimed: false,
        session_id: request.context.session_id,
        agent_id: request.context.agent_id.clone(),
        tool_name: request.call.name.clone(),
        operation: metadata.operation,
        aliases,
        requires_permission: metadata.requires_permission,
        policy_profile: None,
        cwd: Some(cwd.to_string_lossy().into_owned()),
        authorized_worktree: None,
        effective_config_toml: None,
    })
}

/// Evaluate an agent-profile tool-call request against a resolved agent config.
///
/// Path boundaries are checked against the `cwd` argument; `request.cwd` is not read. If `cwd` is
/// `.` or empty, no path counts as external.
#[must_use]
pub fn evaluate_profile_tool_call(
    config: &AgentConfig,
    request: &EvaluateToolCallRequest,
    cwd: &std::path::Path,
) -> EvaluateToolCallResponse {
    evaluate_tool_call(config, request, cwd).response
}

/// Build an agent policy with allow-all command, path and web rules that never prompts.
///
/// It does not allow every tool call: it enables no tools, so it denies process operations and
/// mutating operations that no command, path or web rule covers. Shell commands that cannot be
/// checked against the rules, and invalid operations, are also denied.
#[must_use]
pub fn allow_all_agent_policy() -> AgentPermissionPolicy {
    let config = AgentConfig {
        permission: PermissionConfig {
            tools: BTreeMap::new(),
            command: BTreeMap::from([("*".to_string(), Action::Allow)]),
            command_patterns: BTreeMap::new(),
            command_policy: None,
            read: BTreeMap::from([("*".to_string(), Action::Allow)]),
            write: BTreeMap::from([("*".to_string(), Action::Allow)]),
            edit: BTreeMap::from([("*".to_string(), Action::Allow)]),
            web: BTreeMap::from([("*".to_string(), Action::Allow)]),
            external_directory: Action::Allow,
            refuse_instead_of_asking: None,
        },
        ..AgentConfig::default()
    };
    AgentPermissionPolicy::new(config)
}

/// Wrap an ask callback in an [`Arc`] for builder storage.
#[must_use]
pub fn ask_callback<F>(callback: F) -> PermissionAskCallback
where
    F: Fn(&RuntimePermissionRequest, &EvaluateToolCallResponse) -> PermissionDecision
        + Send
        + Sync
        + 'static,
{
    Arc::new(callback)
}
