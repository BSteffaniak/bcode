//! Tool rules of a session's active skills.
//!
//! A skill names tools by name, alias or capability. Only the plugin that owns a tool knows its
//! aliases and capabilities, so they come from preparing every catalog tool once per catalog
//! revision. Evaluation fails closed: when the active skills or their definitions cannot be read,
//! the call is denied, and when the identity of some tool is unknown, a person decides.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bcode_agent_profile::{ToolPolicyAuthorizationMetadata, tool_policy_authorization_metadata};
use bcode_agent_runtime::{ToolCatalog as _, ToolSource};
use bcode_session_models::SessionId;
use bcode_skill::{evaluate_skill_tool_call, resolve_skill_permission_policy};
use bcode_skill_models::{
    SkillId, SkillPermissionMode, SkillPermissionPolicy, SkillToolDecision, SkillToolDecisionKey,
    SkillToolDecisionScope, SkillToolPolicyOutcome, SkillToolPolicyRequest, SkillToolPolicyTarget,
};
use bcode_tool::{ToolInvocationDescriptor, ToolPreparationRequest};
use futures::StreamExt as _;

use super::session_skills::{self, ActiveSkill};
use super::{ServerState, interaction_operations, tool_catalog};

/// Plugins asked for tool identities at the same time.
const CONCURRENT_PLUGINS: usize = 8;

/// How long an answer that misses an unavailable plugin's tools is used before asking again.
const INCOMPLETE_RETRY: Duration = Duration::from_secs(30);

/// The policy identities of the catalog's tools.
#[derive(Debug, Default)]
struct ToolTargets {
    targets: Vec<SkillToolPolicyTarget>,
    /// Plugins that did not list or identify their tools; what they offer is unknown.
    unavailable: BTreeSet<String>,
}

#[derive(Debug)]
struct CachedTargets {
    /// The catalog revision the targets were prepared from. Each revision is one allocation, and
    /// holding it keeps its address from being reused.
    catalog: Arc<tool_catalog::Snapshot>,
    prepared_at: Instant,
    targets: Arc<ToolTargets>,
}

/// Tool identities of the current catalog revision, shared by every session.
///
/// The identity of a tool is a property of the tool, not of the session that asks: preparation
/// for it carries no arguments.
#[derive(Debug, Default)]
pub struct ToolTargetCache {
    /// Held while loading, so concurrent calls prepare the catalog once.
    cached: tokio::sync::Mutex<Option<CachedTargets>>,
}

impl CachedTargets {
    /// Whether the targets still answer when `published` is the current catalog revision.
    ///
    /// While plugins are unavailable each discovery publishes a new revision, so an answer that
    /// misses them is used until its retry is due, unless a complete revision appears.
    fn answers_for(&self, published: &Arc<tool_catalog::Snapshot>) -> bool {
        let same_revision = Arc::ptr_eq(&self.catalog, published);
        if self.targets.unavailable.is_empty() {
            return same_revision;
        }
        (same_revision || (!published.failures.is_empty() && self.catalog.same_runtime(published)))
            && self.prepared_at.elapsed() < INCOMPLETE_RETRY
    }
}

impl ToolTargetCache {
    /// Let every question about tool identities wait, as a slow plugin does.
    #[cfg(test)]
    pub(super) async fn stall(&self) -> impl Drop + '_ {
        self.cached.lock().await
    }

    /// The targets for the `published` catalog revision, or those `load` returns with the
    /// revision it discovered.
    async fn get<F>(
        &self,
        published: Option<Arc<tool_catalog::Snapshot>>,
        load: impl FnOnce() -> F + Send,
    ) -> Result<Arc<ToolTargets>, String>
    where
        F: Future<Output = Result<(Arc<tool_catalog::Snapshot>, ToolTargets), String>> + Send,
    {
        let mut cached = self.cached.lock().await;
        if let Some(cached) = cached.as_ref()
            && published.is_some_and(|published| cached.answers_for(&published))
        {
            return Ok(Arc::clone(&cached.targets));
        }
        let (catalog, targets) = load().await?;
        let targets = Arc::new(targets);
        *cached = Some(CachedTargets {
            catalog,
            prepared_at: Instant::now(),
            targets: Arc::clone(&targets),
        });
        drop(cached);
        Ok(targets)
    }
}

async fn tool_targets(
    state: &ServerState,
    session_id: SessionId,
) -> Result<Arc<ToolTargets>, String> {
    let published = state.tool_catalog.peek(&state.plugins);
    state
        .skill_tool_targets
        .get(published, || async {
            let catalog = state
                .tool_catalog
                .get(
                    &state.plugins,
                    false,
                    super::tool_preparation_timeout(state),
                )
                .await;
            let mut targets = prepare_tool_targets(state, session_id, &catalog).await?;
            targets.unavailable.extend(catalog.failures.keys().cloned());
            Ok((catalog, targets))
        })
        .await
}

/// Ask every plugin of the catalog for the policy identity of its tools.
///
/// Plugins answer concurrently and each within the preparation timeout, so a slow plugin delays
/// this by one timeout rather than by one per tool.
async fn prepare_tool_targets(
    state: &ServerState,
    session_id: SessionId,
    catalog: &tool_catalog::Snapshot,
) -> Result<ToolTargets, String> {
    let mut tools = BTreeMap::<String, Vec<String>>::new();
    for tool in catalog.catalog_for_runtime(&state.plugins)?.tools() {
        if let ToolSource::Plugin { plugin_id } = tool.source {
            tools
                .entry(plugin_id)
                .or_default()
                .push(tool.definition.name);
        }
    }
    let working_directory = state
        .sessions
        .session_working_directory(session_id)
        .await
        .map_err(|error| error.to_string())?;
    let host_context =
        super::invocation_service_host_context(state, session_id, &working_directory).await?;
    let timeout = super::tool_preparation_timeout(state);
    let mut answers = futures::stream::iter(tools)
        .map(|(plugin_id, tool_names)| {
            let host_context = &host_context;
            async move {
                let mut targets = Vec::new();
                let complete = tokio::time::timeout(timeout, async {
                    for tool_name in tool_names {
                        let prepared = prepare_tool_target(
                            state,
                            session_id,
                            &plugin_id,
                            tool_name,
                            host_context.clone(),
                        )
                        .await;
                        match prepared {
                            Ok(target) => targets.extend(target),
                            Err(error) => {
                                tracing::warn!(plugin_id, %error, "tool policy identities are unavailable");
                                return false;
                            }
                        }
                    }
                    true
                })
                .await
                .unwrap_or_else(|_| {
                    tracing::warn!(plugin_id, "tool policy identities timed out");
                    false
                });
                (plugin_id, targets, complete)
            }
        })
        .buffer_unordered(CONCURRENT_PLUGINS);
    let mut prepared = ToolTargets::default();
    while let Some((plugin_id, targets, complete)) = answers.next().await {
        prepared.targets.extend(targets);
        if !complete {
            prepared.unavailable.insert(plugin_id);
        }
    }
    drop(answers);
    prepared
        .targets
        .sort_by(|left, right| left.name.cmp(&right.name));
    Ok(prepared)
}

/// The identity of one tool, or `None` when its owner answered without a usable one. A skill that
/// names such a tool then has an unresolved reference, which asks.
async fn prepare_tool_target(
    state: &ServerState,
    session_id: SessionId,
    plugin_id: &str,
    tool_name: String,
    host_context: Vec<bcode_tool::ToolHostContextEntry>,
) -> Result<Option<SkillToolPolicyTarget>, bcode_plugin::PluginServiceCallError> {
    let invocation_id = format!("skill-catalog-{tool_name}");
    let scope = super::active_plugin_scope_for_tool_call(state, session_id, &invocation_id).await;
    let request = ToolPreparationRequest {
        invocation: ToolInvocationDescriptor {
            invocation_id,
            tool_name: tool_name.clone(),
            arguments: serde_json::Value::Null,
        },
        host_context,
    };
    let metadata = match super::prepare_plugin_tool(state, plugin_id, &request, scope).await {
        Ok(preparation) => {
            tool_policy_authorization_metadata(&preparation.authorization, &tool_name)
        }
        Err(error @ bcode_plugin::PluginServiceCallError::Invoke(_)) => return Err(error),
        Err(error) => Err(error.to_string()),
    };
    Ok(match metadata {
        Ok(metadata) => Some(skill_tool_policy_target(tool_name, metadata)),
        Err(error) => {
            tracing::warn!(tool_name, %error, "tool has no policy identity for skill rules");
            None
        }
    })
}

pub fn skill_tool_policy_target(
    tool_name: impl Into<String>,
    metadata: ToolPolicyAuthorizationMetadata,
) -> SkillToolPolicyTarget {
    SkillToolPolicyTarget {
        name: tool_name.into(),
        aliases: metadata.aliases,
        compatibility_aliases: metadata.compatibility_aliases,
        capabilities: metadata.capabilities,
        permission_category: metadata.permission_category,
    }
}

/// Whether a policy names tools, which only their owners' identities resolve.
fn names_tools(policy: &SkillPermissionPolicy) -> bool {
    policy.mode != SkillPermissionMode::Disabled && !policy.tools.is_empty()
}

/// What the active skills say about one tool call.
#[derive(Debug)]
pub struct SkillToolJudgement {
    pub outcome: SkillToolPolicyOutcome,
    /// Whether a person's answer may be remembered, and a remembered one applied. It may not
    /// when the question only arises because plugins did not identify their tools.
    pub rememberable: bool,
}

/// Judge a tool call by the rules of the session's active skills.
pub async fn evaluate_active_skill_tool_policy_with_metadata(
    state: &ServerState,
    session_id: SessionId,
    tool_name: &str,
    metadata: &ToolPolicyAuthorizationMetadata,
) -> SkillToolPolicyOutcome {
    judge_active_skill_tool_call(state, session_id, tool_name, metadata)
        .await
        .outcome
}

/// Judge a tool call by the rules of the session's active skills, for a caller that remembers
/// decisions.
pub async fn judge_active_skill_tool_call(
    state: &ServerState,
    session_id: SessionId,
    tool_name: &str,
    metadata: &ToolPolicyAuthorizationMetadata,
) -> SkillToolJudgement {
    let mut rememberable = true;
    let outcome = judge(state, session_id, tool_name, metadata, &mut rememberable)
        .await
        .unwrap_or_else(|reason| {
            tracing::warn!(%session_id, tool_name, reason, "denying a tool call: skill rules cannot be applied");
            SkillToolPolicyOutcome::Deny { reason }
        });
    SkillToolJudgement {
        outcome,
        rememberable,
    }
}

/// Those of `tools` that the active skills refuse whatever the arguments are, so that a search does
/// not offer them. A tool of unknown identity is not among them: its call is judged when it is made.
///
/// # Errors
///
/// Returns the reason when the rules cannot be applied. Every call is refused then.
pub async fn tools_denied_by_active_skills(
    state: &ServerState,
    session_id: SessionId,
    tools: impl Iterator<Item = &str> + Send,
) -> Result<BTreeSet<String>, String> {
    let skills = readable_active_skills(state, session_id).await?;
    let policies = active_policies(&skills)?;
    if !policies
        .iter()
        .any(|(_, policy)| policy.mode == SkillPermissionMode::Strict)
    {
        return Ok(BTreeSet::new());
    }
    let targets = resolved_targets(state, session_id).await?;
    let active_policies = policies
        .iter()
        .map(|(_, policy)| resolve_skill_permission_policy(policy, &targets.targets))
        .collect::<Vec<_>>();
    let denied = tools
        .filter(|name| {
            targets
                .targets
                .iter()
                .find(|target| target.name == *name)
                .is_some_and(|target| {
                    let request = SkillToolPolicyRequest {
                        tool: target.clone(),
                        active_policies: active_policies.clone(),
                    };
                    matches!(
                        evaluate_skill_tool_call(&request),
                        SkillToolPolicyOutcome::Deny { .. }
                    )
                })
        })
        .map(str::to_owned)
        .collect();
    Ok(denied)
}

async fn readable_active_skills(
    state: &ServerState,
    session_id: SessionId,
) -> Result<Vec<ActiveSkill>, String> {
    session_skills::active_skills(state, session_id)
        .await
        .map_err(|error| {
            tracing::warn!(%session_id, %error, "active skills are unreadable");
            "the session's active skills could not be read, so their tool rules cannot be applied"
                .to_owned()
        })
}

async fn resolved_targets(
    state: &ServerState,
    session_id: SessionId,
) -> Result<Arc<ToolTargets>, String> {
    tool_targets(state, session_id).await.map_err(|error| {
        tracing::warn!(%session_id, %error, "skill tool rules are unresolved");
        "the tool catalog could not be loaded, so the active skills' tool rules cannot be applied"
            .to_owned()
    })
}

/// The outcome of the rules, or why they cannot be applied.
async fn judge(
    state: &ServerState,
    session_id: SessionId,
    tool_name: &str,
    metadata: &ToolPolicyAuthorizationMetadata,
    rememberable: &mut bool,
) -> Result<SkillToolPolicyOutcome, String> {
    let skills = readable_active_skills(state, session_id).await?;
    if skills.is_empty() {
        return Ok(SkillToolPolicyOutcome::NoOpinion);
    }
    let policies = active_policies(&skills)?;
    let targets = if policies.iter().any(|(_, policy)| names_tools(policy)) {
        resolved_targets(state, session_id).await?
    } else {
        Arc::default()
    };
    let mut request = SkillToolPolicyRequest {
        tool: skill_tool_policy_target(tool_name, metadata.clone()),
        active_policies: policies
            .iter()
            .map(|(_, policy)| resolve_skill_permission_policy(policy, &targets.targets))
            .collect(),
    };
    let mut outcome = evaluate_skill_tool_call(&request);
    if let SkillToolPolicyOutcome::Ask { reason } | SkillToolPolicyOutcome::Deny { reason } =
        &mut outcome
    {
        let resolved = std::mem::take(&mut request.active_policies);
        for ((skill, _), policy) in policies.iter().zip(resolved) {
            request.active_policies = vec![policy];
            let own = evaluate_skill_tool_call(&request);
            if skill.disabled
                && matches!(
                    own,
                    SkillToolPolicyOutcome::Ask { .. } | SkillToolPolicyOutcome::Deny { .. }
                )
            {
                *reason = format!(
                    "{reason}; the configuration disables skill `{}`, but its rules apply until it is \
                     deactivated in this session",
                    skill.id
                );
            }
        }
    }
    if targets.unavailable.is_empty() || matches!(outcome, SkillToolPolicyOutcome::Deny { .. }) {
        return Ok(outcome);
    }
    // A missing identity can hide that a reference is ambiguous, so it must not allow a call.
    *rememberable = false;
    let unidentified = format!(
        "these plugins did not identify their tools, so the active skills' tool rules may be \
         incomplete: {}",
        targets
            .unavailable
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ")
    );
    Ok(SkillToolPolicyOutcome::Ask {
        reason: match outcome {
            SkillToolPolicyOutcome::Ask { reason } => format!("{reason}; {unidentified}"),
            _ => unidentified,
        },
    })
}

/// The permission policy of every active skill, or why some are unknown.
fn active_policies(
    skills: &[ActiveSkill],
) -> Result<Vec<(&ActiveSkill, &SkillPermissionPolicy)>, String> {
    let mut policies = Vec::new();
    let mut unavailable = Vec::new();
    for skill in skills {
        match &skill.definition {
            Ok(definition) => policies.push((skill, &definition.manifest.permission_policy)),
            Err(error) => unavailable.push(format!("`{}` ({error})", skill.id)),
        }
    }
    if unavailable.is_empty() {
        return Ok(policies);
    }
    Err(format!(
        "active skills could not be loaded, so their tool rules cannot be applied; restore or \
         deactivate them: {}",
        unavailable.join(", ")
    ))
}

/// Why a call is refused without a question, when the user chose that for the tool while these
/// skills are active in this workspace.
pub fn remembered_skill_denial(key: Option<&SkillToolDecisionKey>) -> Option<String> {
    let decision = interaction_operations::remembered_skill_tool_decision(key?)?;
    (decision == SkillToolDecision::Deny).then(|| {
        "tool denied by remembered skill policy decision; `bcode skill clear-decisions` forgets it"
            .to_owned()
    })
}

/// The key a remembered decision about this skill prompt is stored under.
pub async fn skill_tool_decision_key(
    state: &ServerState,
    session_id: SessionId,
    tool_name: &str,
) -> Option<SkillToolDecisionKey> {
    // Without the active skills there is no key, so the call asks instead of being remembered.
    let skill_ids = state.sessions.active_skills(session_id).await.ok()?;
    if skill_ids.is_empty() {
        return None;
    }
    let working_directory = state
        .sessions
        .session_working_directory(session_id)
        .await
        .ok()?;
    Some(
        skill_tool_decision_key_for_working_directory(skill_ids, tool_name, working_directory)
            .await,
    )
}

pub async fn skill_tool_decision_key_for_working_directory(
    skill_ids: BTreeSet<SkillId>,
    tool_name: &str,
    working_directory: PathBuf,
) -> SkillToolDecisionKey {
    SkillToolDecisionKey {
        skill_ids,
        tool_name: tool_name.to_string(),
        scope: SkillToolDecisionScope::Workspace {
            workspace_id: workspace_identity(working_directory).await,
        },
    }
}

async fn workspace_identity(working_directory: PathBuf) -> String {
    let directory = working_directory.clone();
    // Running git and resolving the path block, so they leave the async threads free.
    tokio::task::spawn_blocking(move || {
        git_root_for_path(&directory).or_else(|| directory.canonicalize().ok())
    })
    .await
    .ok()
    .flatten()
    .unwrap_or(working_directory)
    .to_string_lossy()
    .into_owned()
}

fn git_root_for_path(path: &Path) -> Option<PathBuf> {
    let output = Command::new("git")
        .arg("-C")
        .arg(path)
        .arg("rev-parse")
        .arg("--show-toplevel")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8(output.stdout).ok()?;
    let root = stdout.trim();
    if root.is_empty() {
        None
    } else {
        Some(PathBuf::from(root))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn targets(unavailable: &[&str]) -> ToolTargets {
        ToolTargets {
            targets: Vec::new(),
            unavailable: unavailable.iter().map(ToString::to_string).collect(),
        }
    }

    fn revision(failed: &[&str]) -> Arc<tool_catalog::Snapshot> {
        let mut snapshot = tool_catalog::Snapshot::default();
        for plugin in failed {
            snapshot.failures.insert(
                (*plugin).to_owned(),
                crate::tool_host_retry::PreparationFailure::Unavailable,
            );
        }
        Arc::new(snapshot)
    }

    #[tokio::test]
    async fn targets_load_once_per_catalog_revision_even_for_concurrent_calls() {
        let cache = ToolTargetCache::default();
        let loads = AtomicUsize::new(0);
        let get = |catalog: &Arc<tool_catalog::Snapshot>| {
            let loaded = Arc::clone(catalog);
            let loads = &loads;
            cache.get(Some(Arc::clone(catalog)), move || async move {
                loads.fetch_add(1, Ordering::SeqCst);
                tokio::task::yield_now().await;
                Ok((loaded, targets(&[])))
            })
        };
        let first = revision(&[]);
        for result in futures::future::join_all((0..4).map(|_| get(&first))).await {
            result.unwrap();
        }
        assert_eq!(loads.load(Ordering::SeqCst), 1);

        get(&revision(&[])).await.unwrap();
        assert_eq!(loads.load(Ordering::SeqCst), 2, "a new revision reloads");
    }

    #[tokio::test]
    async fn a_failed_load_is_reported_and_not_cached() {
        let cache = ToolTargetCache::default();
        let catalog = revision(&[]);
        assert!(
            cache
                .get(Some(Arc::clone(&catalog)), || async {
                    Err("unavailable".to_owned())
                })
                .await
                .is_err()
        );
        cache
            .get(Some(Arc::clone(&catalog)), || async {
                Ok((Arc::clone(&catalog), targets(&[])))
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn an_incomplete_answer_is_reused_until_its_retry_is_due_or_the_catalog_is_complete() {
        let cache = ToolTargetCache::default();
        let incomplete = async || {
            cache
                .get(Some(revision(&["slow"])), || async {
                    Ok((revision(&["slow"]), targets(&["slow"])))
                })
                .await
                .unwrap()
        };
        let first = incomplete().await;
        assert_eq!(first.unavailable, BTreeSet::from(["slow".to_owned()]));
        assert!(Arc::ptr_eq(&first, &incomplete().await));

        cache.cached.lock().await.as_mut().unwrap().prepared_at =
            Instant::now().checked_sub(INCOMPLETE_RETRY).unwrap();
        assert!(
            !Arc::ptr_eq(&first, &incomplete().await),
            "the retry is due"
        );

        let complete = revision(&[]);
        let recovered = cache
            .get(Some(Arc::clone(&complete)), || async {
                Ok((complete, targets(&[])))
            })
            .await
            .unwrap();
        assert!(recovered.unavailable.is_empty());
    }
}
