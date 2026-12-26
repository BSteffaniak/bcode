//! Portable skill discovery access.

use std::future::Future;

/// Secret-safe skill application failure.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SkillApplicationFailure {
    /// Stable diagnostic code.
    pub code: String,
    /// Normalized public message.
    pub message: String,
}

/// Discovery supplied by the owning application without exposing registry internals.
/// Session activation and invocation remain session-owned operations.
pub trait SkillApplication: Sync {
    /// Read the skill inventory and discovery diagnostics.
    ///
    /// The owning application discovers them when it starts, so later changes to skill files are
    /// missing. A session discovers skills from its own working directory and can offer others.
    ///
    /// When skills are disabled, the result is an empty inventory, not an error.
    ///
    /// # Errors
    ///
    /// Returns an error when the owning application cannot serve the request.
    fn list_skills(
        &self,
    ) -> impl Future<Output = Result<crate::SkillList, SkillApplicationFailure>> + Send;
    /// Describe one known skill, rejecting disabled or missing registries.
    ///
    /// # Errors
    ///
    /// Returns an error when the owning application cannot serve the request, skills are
    /// disabled, or the skill is unknown, disabled, or cannot be loaded.
    fn describe_skill(
        &self,
        skill_id: crate::SkillId,
    ) -> impl Future<Output = Result<crate::SkillManifest, SkillApplicationFailure>> + Send;
}
