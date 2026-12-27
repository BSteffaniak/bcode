//! The skills of a session, and what its active skills declare.
//!
//! A session discovers skills from its own working directory, whichever client or daemon asks. An
//! active skill stays in force until it is deactivated in the session, so one that the
//! configuration has disabled since is still loaded, and one that cannot be loaded is reported
//! rather than left out.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bcode_session::SessionError;
use bcode_session_models::SessionId;
use bcode_skill::SkillRegistry;
use bcode_skill_models::{SkillId, SkillManifest};

use super::ServerState;

/// How long a discovery that did not find an active skill is used before looking again.
const MISSING_RETRY: Duration = Duration::from_secs(5);

/// The skills discovered for a session, for as long as its configuration and working directory
/// stay the same.
#[derive(Debug)]
pub struct SessionSkills {
    pub working_directory: PathBuf,
    /// The skills offered in the session, or `None` when its configuration turns skills off.
    pub offered: Option<Arc<SkillRegistry>>,
    /// A later discovery for active skills that are not among the offered ones.
    pub for_active: Option<LaterDiscovery>,
}

impl SessionSkills {
    pub fn new(working_directory: PathBuf, offered: Option<SkillRegistry>) -> Self {
        Self {
            working_directory,
            offered: offered.map(Arc::new),
            for_active: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LaterDiscovery {
    pub discovered_at: Instant,
    registry: Option<Arc<SkillRegistry>>,
}

/// One skill that is active in a session.
#[derive(Debug, Clone)]
pub struct ActiveSkill {
    pub id: SkillId,
    /// The sequence of the event that activated the skill last.
    pub activated_event_seq: u64,
    /// Whether the configuration disables the skill, which does not end it in this session.
    pub disabled: bool,
    /// The skill's current definition, or why it cannot be loaded.
    pub definition: Result<ActiveSkillDefinition, String>,
}

/// The definition of an active skill and the registry it comes from.
#[derive(Debug, Clone)]
pub struct ActiveSkillDefinition {
    pub manifest: SkillManifest,
    pub registry: Arc<SkillRegistry>,
}

/// Discover skills off the async threads, since that reads many files.
pub async fn discover(
    config: bcode_config::BcodeConfig,
    working_directory: PathBuf,
) -> Option<SkillRegistry> {
    tokio::task::spawn_blocking(move || super::build_skill_registry(&config, &working_directory))
        .await
        .ok()
        .flatten()
}

fn knows(registry: Option<&Arc<SkillRegistry>>, id: &SkillId) -> bool {
    registry.is_some_and(|registry| registry.summary(id).is_some())
}

/// Discover the `missing` active skills, which the session's offered skills do not include: they
/// were not there when those were discovered, or the configuration turns skills off.
///
/// Tool checks ask for this, so the result is kept. One that lacks a skill is only kept briefly,
/// because the skill may be restored.
async fn discover_for_active(
    state: &ServerState,
    session_id: SessionId,
    mut config: bcode_config::BcodeConfig,
    offered: Option<&Arc<SkillRegistry>>,
    missing: &[&SkillId],
) -> Result<Option<Arc<SkillRegistry>>, SessionError> {
    let kept = state
        .session_skills
        .lock()
        .await
        .get(&session_id)
        .and_then(|skills| skills.for_active.clone());
    if let Some(kept) = kept
        && (kept.discovered_at.elapsed() < MISSING_RETRY
            || missing.iter().all(|id| knows(kept.registry.as_ref(), id)))
    {
        return Ok(kept.registry);
    }
    config.skills.enabled = true;
    let working_directory = state.sessions.session_working_directory(session_id).await?;
    let registry = discover(config, working_directory).await.map(Arc::new);
    // Keep it only with the offered skills it was discovered next to: a new configuration or
    // working directory replaces those.
    if let Some(skills) = state.session_skills.lock().await.get_mut(&session_id)
        && match (&skills.offered, offered) {
            (Some(current), Some(offered)) => Arc::ptr_eq(current, offered),
            (None, None) => true,
            _ => false,
        }
    {
        skills.for_active = Some(LaterDiscovery {
            discovered_at: Instant::now(),
            registry: registry.clone(),
        });
    }
    Ok(registry)
}

/// The skills active in the session, each with its definition.
///
/// # Errors
///
/// Returns an error when the session, or the set of its active skills, cannot be read.
pub async fn active_skills(
    state: &ServerState,
    session_id: SessionId,
) -> Result<Vec<ActiveSkill>, SessionError> {
    let ids = state.sessions.active_skill_activations(session_id).await?;
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let known = Box::pin(state.session_skills(session_id)).await;
    let config = state.session_config(session_id).await;
    let skills_enabled = config.skills.enabled;
    let disabled_ids = config.skills.disabled_skill_ids();
    let missing = ids
        .keys()
        .filter(|id| !knows(known.as_ref(), id))
        .collect::<Vec<_>>();
    let later = if missing.is_empty() {
        None
    } else {
        Box::pin(discover_for_active(
            state,
            session_id,
            config,
            known.as_ref(),
            &missing,
        ))
        .await?
    };
    Ok(ids
        .into_iter()
        .map(|(id, activated_event_seq)| {
            let registry = if knows(known.as_ref(), &id) {
                &known
            } else {
                &later
            };
            let definition = registry.as_ref().map_or_else(
                || Err("skills could not be discovered".to_owned()),
                |registry| {
                    registry
                        .manifest(&id)
                        .map(|manifest| ActiveSkillDefinition {
                            manifest,
                            registry: Arc::clone(registry),
                        })
                        .map_err(|error| error.to_string())
                },
            );
            ActiveSkill {
                disabled: !skills_enabled || disabled_ids.contains(&id),
                activated_event_seq,
                id,
                definition,
            }
        })
        .collect())
}
