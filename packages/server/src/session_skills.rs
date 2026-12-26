//! The skills of a session, and what its active skills declare.
//!
//! A session discovers skills from its own working directory, whichever client or daemon asks. An
//! active skill stays in force until it is deactivated in the session, so one that the
//! configuration has disabled since is still loaded, and one that cannot be loaded is reported
//! rather than left out.

use std::path::PathBuf;
use std::sync::Arc;

use bcode_session::SessionError;
use bcode_session_models::SessionId;
use bcode_skill::SkillRegistry;
use bcode_skill_models::{SkillId, SkillManifest};

use super::ServerState;

/// One skill that is active in a session.
#[derive(Debug, Clone)]
pub struct ActiveSkill {
    pub id: SkillId,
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

/// The skills active in the session, each with its definition.
///
/// # Errors
///
/// Returns an error when the session, or the set of its active skills, cannot be read.
pub async fn active_skills(
    state: &ServerState,
    session_id: SessionId,
) -> Result<Vec<ActiveSkill>, SessionError> {
    let ids = state.sessions.active_skills(session_id).await?;
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut config = state.session_config(session_id).await;
    let skills_enabled = config.skills.enabled;
    let disabled_ids = config.skills.disabled_skill_ids();
    let known = state.session_skills(session_id).await.map(Arc::new);
    let is_known = |id: &SkillId| {
        known
            .as_ref()
            .is_some_and(|registry| registry.summary(id).is_some())
    };
    // A skill that was missing when the session discovered its skills may be back, and with
    // skills turned off none were discovered.
    let fresh = if ids.iter().all(is_known) {
        None
    } else {
        config.skills.enabled = true;
        let working_directory = state.sessions.session_working_directory(session_id).await?;
        discover(config, working_directory).await.map(Arc::new)
    };
    Ok(ids
        .into_iter()
        .map(|id| {
            let registry = if is_known(&id) { &known } else { &fresh };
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
                id,
                definition,
            }
        })
        .collect())
}
