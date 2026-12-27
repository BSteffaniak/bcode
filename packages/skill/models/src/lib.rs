#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Shared skill models for Bcode.
//!
//! This crate contains leaf data types for the skill domain and the
//! [`application::SkillApplication`] discovery trait.

pub mod application;

use bcode_tool::UnresolvedToolReference;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{Display, Formatter};
use std::str::FromStr;

/// Stable skill identifier.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SkillId(pub String);

impl SkillId {
    /// Create a skill ID without validation.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Return the string representation.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Display for SkillId {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for SkillId {
    type Err = SkillError;

    /// Parse a skill ID, keeping any surrounding whitespace.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::InvalidSkillId`] when `value` is empty or only whitespace.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.trim().is_empty() {
            Err(SkillError::InvalidSkillId(value.to_string()))
        } else {
            Ok(Self(value.to_string()))
        }
    }
}

/// Source kind for a discovered skill.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillSourceKind {
    /// Repository-local source such as `.bcode/skills` or `skills`.
    Repository,
    /// Compatibility source such as `.claude/skills`.
    Compatibility,
    /// User-level configuration or state directory source.
    User,
    /// Explicitly configured path source.
    Configured,
    /// Bundled Bcode or plugin distribution source.
    Bundled,
    /// Plugin-provided virtual source.
    Plugin,
}

/// Provenance for a discovered skill.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SkillSource {
    pub kind: SkillSourceKind,
    pub label: String,
    /// The skill's directory or Markdown file, when known.
    #[serde(default)]
    pub path: Option<String>,
    /// Rank among sources; the lower value wins when skill IDs collide.
    pub precedence: u16,
}

/// Activation metadata declared by a skill.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillActivation {
    /// Words or phrases that cause the skill to be suggested when a prompt contains them.
    #[serde(default)]
    pub keywords: Vec<String>,
    /// Declared file patterns. Bcode does not currently match files against them.
    #[serde(default, alias = "file-patterns")]
    pub file_patterns: Vec<String>,
}

/// Advisory permission metadata declared by a skill.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillPermissionHints {
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub categories: Vec<String>,
    /// The entries of `tools` as references not yet matched to available tools.
    #[serde(default)]
    pub unresolved_tools: Vec<UnresolvedToolReference>,
}

/// Canonical permission policy requested by a skill.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillPermissionPolicy {
    #[serde(default)]
    pub mode: SkillPermissionMode,
    #[serde(default)]
    pub tools: Vec<UnresolvedToolReference>,
    #[serde(default)]
    pub categories: Vec<String>,
}

/// Skill-requested permission enforcement mode.
///
/// Except in [`Self::Disabled`] mode, a policy with unknown or ambiguous tool references asks
/// about every tool call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillPermissionMode {
    /// The default: no opinion if the policy declares no tools or categories, otherwise ask
    /// before undeclared tool use.
    #[default]
    Inherit,
    /// Ask before undeclared tool use, the same as [`Self::Ask`].
    Enforce,
    /// Ask before undeclared tool use.
    Ask,
    /// Warn but continue when undeclared tools are requested.
    Warn,
    /// Deny undeclared tool use without asking.
    Strict,
    /// Disable skill permission enforcement for this skill.
    Disabled,
}

/// Resolved skill permission policy ready for tool-call evaluation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedSkillPermissionPolicy {
    pub mode: SkillPermissionMode,
    #[serde(default)]
    pub selectors: Vec<bcode_tool::ResolvedToolSelector>,
    #[serde(default)]
    pub unknown_references: Vec<UnresolvedToolReference>,
    #[serde(default)]
    pub ambiguous_references: Vec<bcode_tool::ToolReferenceResolution>,
}

/// Owner-prepared tool identity used for skill policy selector matching.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillToolPolicyTarget {
    /// Canonical model-callable tool name.
    pub name: String,
    /// Owner-declared aliases.
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Owner-declared source-ecosystem aliases.
    #[serde(default)]
    pub compatibility_aliases: Vec<bcode_tool::ToolCompatibilityAlias>,
    /// Owner-declared capabilities.
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Owner-declared permission category.
    #[serde(default)]
    pub permission_category: Option<String>,
}

/// Request to evaluate one tool call against active skill policies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillToolPolicyRequest {
    /// Owner-prepared identity evaluated against active skill selectors.
    pub tool: SkillToolPolicyTarget,
    /// Active resolved skill policies.
    #[serde(default)]
    pub active_policies: Vec<ResolvedSkillPermissionPolicy>,
}

/// Skill-owned tool policy outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum SkillToolPolicyOutcome {
    /// Skills have no opinion about this call.
    NoOpinion,
    /// The tool call is allowed by skill policy.
    Allow { reason: String },
    /// The tool call should continue with a warning.
    Warn { reason: String },
    /// The host should ask the user before continuing.
    Ask { reason: String },
    /// The tool call is denied by skill policy.
    Deny { reason: String },
}

/// Canonical model policy requested by a skill.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillModelPolicy {
    /// Model to use if there is no `required` one and the session is still on its default
    /// model selection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred: Option<SkillModelRequest>,
    /// Model to switch to whatever the current selection is. Host configuration decides what
    /// happens if it cannot be resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required: Option<SkillModelRequest>,
    /// Skill-wide thinking effort, including skills that do not select a model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_effort: Option<SkillThinkingEffort>,
}

/// Skill-requested model selection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillModelRequest {
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_effort: Option<SkillThinkingEffort>,
}

/// Skill-requested thinking/reasoning effort.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillThinkingEffort {
    /// The effort as written in the skill.
    pub source_label: String,
    /// Set when the written value is a recognized provider-independent level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normalized_level: Option<GenericThinkingEffort>,
    /// An unrecognized written value, to be passed to the provider as is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_value: Option<String>,
}

/// Provider-independent thinking effort labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GenericThinkingEffort {
    Minimal,
    Low,
    Medium,
    High,
}

/// Compact skill metadata used for listing and matching.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillSummary {
    pub id: SkillId,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    pub source: SkillSource,
    #[serde(default)]
    pub activation: SkillActivation,
    #[serde(default)]
    pub diagnostics: Vec<SkillDiagnostic>,
    /// Keeps the skill out of the catalog advertised to the model.
    #[serde(default)]
    pub disable_model_invocation: bool,
}

impl SkillSummary {
    /// The description on one line, for a list.
    #[must_use]
    pub fn description_line(&self) -> Option<String> {
        let description = self.description.as_deref()?;
        Some(description.split_whitespace().collect::<Vec<_>>().join(" "))
    }
}

/// Full validated skill manifest plus markdown instructions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillManifest {
    pub summary: SkillSummary,
    /// Declared permissions for information; enforcement uses `permission_policy`.
    #[serde(default)]
    pub permissions: SkillPermissionHints,
    #[serde(default)]
    pub permission_policy: SkillPermissionPolicy,
    #[serde(default)]
    pub model_policy: SkillModelPolicy,
    pub instructions: String,
    /// Additional key-value metadata. The `SKILL.md` parser leaves it empty.
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

/// Diagnostic emitted while discovering or loading skills.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillDiagnostic {
    pub severity: SkillDiagnosticSeverity,
    pub message: String,
    #[serde(default)]
    pub path: Option<String>,
}

/// Diagnostic severity for skill loading.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillDiagnosticSeverity {
    Info,
    Warning,
    Error,
}

/// Compact skill summaries and the diagnostics found while listing them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillList {
    pub skills: Vec<SkillSummary>,
    #[serde(default)]
    pub diagnostics: Vec<SkillDiagnostic>,
}

/// Request to describe a skill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DescribeSkillRequest {
    pub skill_id: SkillId,
}

/// Request to load active skill context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillContextRequest {
    pub skill_id: SkillId,
    #[serde(default)]
    pub max_bytes: Option<usize>,
}

/// Skill context for model prompt injection, or an active skill whose context is unavailable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillContextResponse {
    pub skill_id: SkillId,
    pub context: String,
    pub source: SkillSource,
    /// Length of `context` in bytes.
    pub bytes_loaded: usize,
    /// Whether `context` reached its byte budget, and so may have been cut short.
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_policy: Option<SkillModelPolicy>,
    /// Why an active skill has no `context`: it cannot be loaded, or the configuration disables
    /// it. It still applies to the session until it is deactivated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<String>,
}

/// Skill activation mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillActivationMode {
    Explicit,
    Suggested,
    Automatic,
}

/// Request to invoke optional plugin-backed skill behavior.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvokeSkillRequest {
    pub skill_id: SkillId,
    #[serde(default)]
    pub args: BTreeMap<String, String>,
    pub mode: SkillActivationMode,
}

/// Response from skill invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvokeSkillResponse {
    pub success: bool,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub activated: bool,
}

/// Errors returned by skill operations.
///
/// * Invalid skill IDs or malformed metadata.
/// * Unknown or disabled skills.
/// * Context budget or provider failures.
#[derive(Debug, Clone, thiserror::Error, Serialize, Deserialize)]
pub enum SkillError {
    #[error("invalid skill id: {0}")]
    InvalidSkillId(String),
    #[error("unknown skill: {0}")]
    UnknownSkill(String),
    #[error("skill is disabled: {0}")]
    DisabledSkill(String),
    #[error("invalid skill metadata: {0}")]
    InvalidMetadata(String),
    #[error("skill context budget exceeded: {0}")]
    ContextBudgetExceeded(String),
    #[error("skill execution failed: {0}")]
    ExecutionFailed(String),
}

/// Remembered decision for a skill-governed tool permission check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillToolDecision {
    /// Allow the matching skill/tool combination without another skill-policy prompt.
    Allow,
    /// Deny the matching skill/tool combination without another skill-policy prompt.
    Deny,
}

/// Scope where a remembered skill tool decision applies.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillToolDecisionScope {
    /// Applies only to lookups with this scope, not to those for a workspace.
    Global,
    /// Applies only for the identified workspace.
    Workspace { workspace_id: String },
}

/// Stable lookup key for remembered skill tool decisions.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SkillToolDecisionKey {
    /// Sorted set of active skills that produced the permission policy.
    pub skill_ids: BTreeSet<SkillId>,
    /// Canonical service tool name.
    pub tool_name: String,
    /// Decision applicability scope.
    pub scope: SkillToolDecisionScope,
}

/// One remembered skill tool policy decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillToolDecisionEntry {
    /// Lookup key.
    pub key: SkillToolDecisionKey,
    /// Remembered decision.
    pub decision: SkillToolDecision,
    /// Unix epoch milliseconds when the decision was remembered.
    pub remembered_at_ms: u64,
    /// Optional human-readable note explaining why this was remembered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Persisted skill tool decision state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillToolDecisionState {
    /// Remembered decisions.
    #[serde(default)]
    pub decisions: Vec<SkillToolDecisionEntry>,
}

impl SkillToolDecisionState {
    /// Return the remembered decision whose key equals `key`, if any.
    ///
    /// A [`SkillToolDecisionScope::Global`] entry does not match a workspace key.
    #[must_use]
    pub fn decision_for(&self, key: &SkillToolDecisionKey) -> Option<&SkillToolDecisionEntry> {
        self.decisions.iter().find(|entry| &entry.key == key)
    }

    /// Upsert one remembered decision, replacing any existing entry with the same key.
    pub fn upsert(&mut self, entry: SkillToolDecisionEntry) {
        self.decisions.retain(|existing| existing.key != entry.key);
        self.decisions.push(entry);
        self.decisions
            .sort_by(|left, right| left.key.cmp(&right.key));
    }
}
