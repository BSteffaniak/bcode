#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Agent profile service contract types for Bcode.
//!
//! Agent profiles are generic session-scoped operating profiles. Plugins can
//! provide profiles such as `plan`, `build`, `review`, or project-specific
//! agents, along with prompt context and tool-call policy decisions.

pub mod application;
pub mod client_profile;

use bcode_session_models::SessionId;
use bcode_tool::{
    ToolAuthorizationFact, ToolDefinition, ToolPreparationRequest, ToolPreparationResponse,
};
use serde::{Deserialize, Serialize};

/// Plugin service interface for agent profile providers.
pub const AGENT_PROFILE_INTERFACE_ID: &str = "bcode.agent-profile/v1";

/// Operation for listing available agent profiles.
pub const OP_LIST_AGENTS: &str = "list_agents";

/// Operation for retrieving prompt/tool context for the active agent profile.
pub const OP_AGENT_CONTEXT: &str = "agent_context";

/// Operation for evaluating a tool call against an agent profile.
pub const OP_EVALUATE_TOOL_CALL: &str = "evaluate_tool_call";

/// Read-only declarative command-policy preview; never executes or grants permission.
pub const OP_PREVIEW_COMMAND: &str = "preview_command";

/// Request for [`OP_PREVIEW_COMMAND`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewCommandRequest {
    /// Agent profile to inspect.
    pub agent_id: String,
    /// Shell source, used only for analysis and never echoed in the response.
    pub command: String,
    /// Explicit working directory for path-policy interpretation.
    pub cwd: String,
    /// Resolved declarative configuration. Invalid configuration must not fall back.
    pub effective_config_toml: String,
}

/// Secret-safe parsed command leaf, without argument or assignment values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewCommandSubject {
    /// Source range in the original command.
    pub span: bcode_shell_command_analysis_models::ShellSourceSpan,
    /// Word source ranges and whether expansion is required.
    pub words: Vec<PreviewCommandWord>,
    /// Assignment source ranges; names and values are deliberately omitted.
    pub assignments: Vec<bcode_shell_command_analysis_models::ShellSourceSpan>,
}

/// A parsed word represented without its potentially sensitive value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewCommandWord {
    /// Source range in the original command.
    pub span: bcode_shell_command_analysis_models::ShellSourceSpan,
    /// Whether the complete value requires runtime expansion.
    pub dynamic: bool,
    /// Parser-proven argv cardinality: `one` or `many`; omitted for static words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cardinality: Option<String>,
}

/// One configured rule matched by the canonical policy evaluator.
/// Rule values are intentionally represented by indices rather than potentially secret text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewCommandMatch {
    /// Zero-based parsed command index.
    pub subject_index: usize,
    /// Zero is the implicit legacy base; explicit layers start at one.
    pub layer_index: usize,
    /// Zero-based rule index within its sorted rule map.
    pub rule_index: usize,
    /// `command` or `command_patterns`.
    pub rule_kind: String,
    /// Whether this rule determined the leaf decision.
    pub winning: bool,
    /// Configured action, not a runtime grant.
    pub decision: AgentDecision,
    /// Whether the rule is broad rather than an exact literal rule.
    pub broad: bool,
    /// Regex flags used by slash-delimited word regex tokens.
    pub regex_flags: Vec<String>,
    /// Whether runtime expansion prevents proving that this rule applies for every value.
    /// For allows, a possible match is diagnostic-only and grants no permission.
    pub uncertain: bool,
}

/// Response for [`OP_PREVIEW_COMMAND`]. An allow is not a full authorization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewCommandResponse {
    /// Profile inspected.
    pub agent_id: String,
    /// Always `declarative_command_policy` for this operation.
    pub scope: String,
    /// Always false: resource, tool, skill, and runtime approvals are not granted.
    pub full_authorization: bool,
    /// Aggregate policy result through the enforcement evaluator.
    pub decision: AgentDecision,
    /// Whether the evaluator selected a configured rule.
    pub matched_rule: bool,
    /// Secret-safe rule locators emitted by the canonical enforcement evaluator.
    pub matches: Vec<PreviewCommandMatch>,
    /// Parsed leaves, represented only by source geometry.
    pub subjects: Vec<PreviewCommandSubject>,
    /// False for unsupported or malformed shell syntax; the result fails closed.
    pub analysis_valid: bool,
}

/// Read-only, best-effort preview of the tools an agent will likely ask a person about under the
/// current policy, so a launcher can offer to pre-approve them. Never grants anything.
pub const OP_PREVIEW_TOOL_APPROVALS: &str = "preview_tool_approvals";

/// Request for [`OP_PREVIEW_TOOL_APPROVALS`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewToolApprovalsRequest {
    /// Agent profile to preview; the provider's default agent when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// Exact tools the agent's turns are limited to; every tool the agent enables when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_allowlist: Option<Vec<String>>,
    /// Resolved declarative configuration; the provider's own configuration when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_config_toml: Option<Box<String>>,
}

/// How likely a tool is to ask a person, from its rules alone (no particular call).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolApprovalLikelihood {
    /// Calls the rules do not single out ask: the tool's fallback is `ask`.
    Asks,
    /// Some calls ask: a rule for particular commands, paths or URLs says `ask`.
    MayAsk,
}

/// One tool that will likely ask.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolApprovalPreview {
    /// Exact model-callable tool name.
    pub tool: String,
    /// How likely it asks.
    pub likelihood: ToolApprovalLikelihood,
    /// Why, in a short phrase.
    pub reason: String,
}

/// Response for [`OP_PREVIEW_TOOL_APPROVALS`].
///
/// Best effort: it lists tools whose rules make them ask (exact tool rules and the shell,
/// filesystem and web rule categories). A tool without rules that changes something asks too
/// when the call is mutating, which no preview can tell without the call; such tools are not
/// listed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewToolApprovalsResponse {
    /// The agent previewed.
    pub agent_id: String,
    /// The tools that will likely ask, in tool-name order.
    pub tools: Vec<ToolApprovalPreview>,
}

/// Operation for reporting the active policy config source/status.
pub const OP_POLICY_STATUS: &str = "policy_status";

/// Operation for resolving one exact normalized policy/profile identity.
pub const OP_RESOLVE_POLICY_PROFILE_IDENTITY: &str = "resolve_policy_profile_identity";

/// Agent profile metadata shown in the TUI and command palette.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInfo {
    /// Stable profile identifier, e.g. `plan` or `build`.
    pub id: String,
    /// Human-readable display name.
    pub name: String,
    /// Human-readable description.
    pub description: String,
    /// Optional compact UI badge.
    #[serde(default)]
    pub badge: Option<String>,
    /// Optional UI accent color, encoded as `#RRGGBB`.
    #[serde(default)]
    pub accent: Option<String>,
    /// Optional slash-command aliases.
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Whether this profile is the provider's default.
    #[serde(default)]
    pub is_default: bool,
    /// Whether the profile only reads and plans, never changing files or running edits.
    /// Native agents run such a profile in their own read-only (plan) mode.
    #[serde(default)]
    pub read_only: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentListRequest {
    /// Fully resolved declarative configuration encoded as TOML by the client.
    ///
    /// This carries declarative config layers only. Agent-profile providers remain
    /// responsible for layering their own manifest-declared defaults beneath it and
    /// the runtime permissions state above it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_config_toml: Option<Box<String>>,
}

/// Response returned by [`OP_LIST_AGENTS`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentList {
    /// Available agent profiles.
    pub agents: Vec<AgentInfo>,
}

/// Request for [`OP_AGENT_CONTEXT`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentContextRequest {
    /// Session ID using the active agent.
    pub session_id: SessionId,
    /// Active agent profile ID.
    pub agent_id: String,
    /// Tool definitions discovered from currently loaded tool provider plugins.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_tools: Vec<ToolDefinition>,
    /// When `true`, `available_tools` is the exhaustive set of Bcode tools exposed to this
    /// caller, so an empty list means zero Bcode tools are available (rather than falling back
    /// to all configured agent tools).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub available_tools_authoritative: bool,
    /// Fully resolved declarative configuration encoded as TOML by the client.
    ///
    /// This carries declarative config layers only. Agent-profile providers remain
    /// responsible for layering their own manifest-declared defaults beneath it and
    /// the runtime permissions state above it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_config_toml: Option<Box<String>>,
    /// Tools a connected client application offers in this session through a session claim.
    ///
    /// The claim exposes them like default-enabled tools; it grants no permission, and explicit
    /// configuration that disables a tool still applies.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub claimed_tools: Vec<String>,
    /// The claimed tools whose provider declared them mutating, a subset of `claimed_tools`.
    /// Agents that must not change project state leave these hidden.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub claimed_mutating_tools: Vec<String>,
}

/// Response returned by [`OP_AGENT_CONTEXT`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentContextResponse {
    /// Optional system-prompt suffix contributed by the active agent.
    #[serde(default)]
    pub system_prompt_suffix: Option<String>,
    /// Optional generic operating-mode label, such as `read_only` or `implementation`.
    #[serde(default)]
    pub operating_mode: Option<String>,
    /// Optional exact list of tool names exposed to the model.
    #[serde(default)]
    pub enabled_tools: Option<Vec<String>>,
}

/// Namespace for the standard owner-produced agent policy authorization fact.
pub const TOOL_POLICY_AUTHORIZATION_NAMESPACE: &str = "bcode.agent-policy.tool";

/// Current schema version for [`ToolPolicyAuthorizationMetadata`].
pub const TOOL_POLICY_AUTHORIZATION_SCHEMA_VERSION: u32 = 3;

/// Action for invoking a tool under the standard agent policy authorization fact.
pub const TOOL_POLICY_AUTHORIZATION_ACTION_INVOKE: &str = "invoke";

/// Tool-owner-produced agent policy operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolPolicyOperation {
    /// Evaluate shell command policy using owner-produced structured analysis.
    Command {
        /// Original command retained for diagnostics and schema compatibility checks.
        command: Option<String>,
        /// Complete or explicitly incomplete analysis produced by the shell owner.
        analysis: Option<bcode_shell_command_analysis_models::ShellAnalysis>,
        /// Fatal owner-side analysis failure. Exactly one of `analysis` or `analysis_error` is
        /// expected for a well-formed shell authorization fact.
        analysis_error: Option<bcode_shell_command_analysis_models::ShellAnalysisError>,
    },
    /// Evaluate web policy for an owner-extracted URL.
    Web { url: Option<String> },
    /// Evaluate read policy for owner-extracted paths.
    Read { paths: Vec<String> },
    /// Evaluate write/edit policy for owner-extracted paths.
    Write {
        paths: Vec<String>,
        category: String,
    },
    /// Literal, non-shell process execution. The executable has its own `process.<name>`
    /// tool selector; argv never becomes shell text or grants resource access.
    Process {
        executable: String,
        arguments: Vec<String>,
        working_directory: Option<String>,
        read_paths: Vec<String>,
        write_paths: Vec<String>,
        network_urls: Vec<String>,
    },
    /// All resource operations must be authorized. Nested compounds are rejected by policy.
    Compound { operations: Vec<Self> },
    /// Read-only operation requiring no domain-specific evaluation.
    ReadOnly,
    /// Mutating operation requiring explicit tool enablement/permission.
    Mutating,
}

/// Tool-owner-produced policy identity used for selector matching.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolPolicyIdentity {
    /// Backward-compatible or user-facing aliases that may enable this tool.
    pub aliases: Vec<String>,
    /// Source-ecosystem aliases this tool provider declares it can satisfy.
    pub compatibility_aliases: Vec<bcode_tool::ToolCompatibilityAlias>,
    /// Declarative capabilities this tool provides for policy matching.
    pub capabilities: Vec<String>,
    /// Permission category used by policy providers for grouped rules.
    pub permission_category: Option<String>,
}

/// Tool-owner-produced preparation policy encoded into the standard authorization fact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolPolicyPreparation {
    /// Whether this invocation requires explicit permission absent a stronger policy decision.
    pub requires_permission: bool,
    /// Owner-declared policy identity.
    pub identity: ToolPolicyIdentity,
    /// Owner-extracted operation and resources.
    pub operation: ToolPolicyOperation,
    /// Opaque tool-owner invocation descriptor.
    pub descriptor: serde_json::Value,
}

impl ToolPolicyPreparation {
    /// Create an owner preparation policy with no aliases, capabilities, or permission category.
    #[must_use]
    pub fn new(requires_permission: bool, operation: ToolPolicyOperation) -> Self {
        Self {
            requires_permission,
            identity: ToolPolicyIdentity::default(),
            operation,
            descriptor: serde_json::Value::Null,
        }
    }

    /// Attach owner-declared policy identity.
    #[must_use]
    pub fn with_identity(mut self, identity: ToolPolicyIdentity) -> Self {
        self.identity = identity;
        self
    }

    /// Attach an opaque tool-owner invocation descriptor.
    #[must_use]
    pub fn with_descriptor(mut self, descriptor: serde_json::Value) -> Self {
        self.descriptor = descriptor;
        self
    }

    /// Create an explicitly permission-free read-only policy.
    #[must_use]
    pub fn read_only() -> Self {
        Self::new(false, ToolPolicyOperation::ReadOnly)
    }
}

/// Tool-owner-produced metadata consumed only by the agent policy adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolPolicyAuthorizationMetadata {
    /// Whether the owner requires explicit permission absent a stronger policy decision.
    pub requires_permission: bool,
    /// Tool aliases used for policy selector matching.
    pub aliases: Vec<String>,
    /// Source-ecosystem aliases used for policy selector matching.
    pub compatibility_aliases: Vec<bcode_tool::ToolCompatibilityAlias>,
    /// Owner-declared capabilities used for policy selector matching.
    pub capabilities: Vec<String>,
    /// Owner-declared permission category.
    pub permission_category: Option<String>,
    /// Owner-extracted policy operation and resources.
    pub operation: ToolPolicyOperation,
}

impl ToolPolicyAuthorizationMetadata {
    /// Return whether this operation is read-only.
    #[must_use]
    pub const fn is_read_only(&self) -> bool {
        matches!(
            self.operation,
            ToolPolicyOperation::Web { .. }
                | ToolPolicyOperation::Read { .. }
                | ToolPolicyOperation::ReadOnly
        )
    }

    /// Return a stable operation class for diagnostics and tracing.
    #[must_use]
    pub const fn operation_name(&self) -> &'static str {
        match self.operation {
            ToolPolicyOperation::Command { .. } => "command",
            ToolPolicyOperation::Web { .. } => "web",
            ToolPolicyOperation::Read { .. } => "read",
            ToolPolicyOperation::Write { .. } => "write",
            ToolPolicyOperation::Process { .. } => "process",
            ToolPolicyOperation::Compound { .. } => "compound",
            ToolPolicyOperation::ReadOnly => "read_only",
            ToolPolicyOperation::Mutating => "mutating",
        }
    }
}

/// Prepare authorization using a tool-owner-supplied operation and identity.
///
/// This helper centralizes the standard authorization envelope while leaving domain extraction and
/// analysis entirely with the tool owner.
///
/// # Errors
///
/// Returns an error when the requested tool name does not match `definition` or the authorization
/// metadata cannot be encoded.
pub fn prepare_tool_policy_with_operation(
    request: &ToolPreparationRequest,
    definition: &ToolDefinition,
    requires_permission: bool,
    identity: ToolPolicyIdentity,
    operation: ToolPolicyOperation,
) -> Result<ToolPreparationResponse, String> {
    prepare_tool_policy(
        request,
        definition,
        ToolPolicyPreparation {
            requires_permission,
            identity,
            operation,
            descriptor: serde_json::Value::Null,
        },
    )
}

/// Prepare the standard agent-policy fact for one owner-supplied tool definition.
///
/// # Errors
///
/// Returns an error when the requested tool name does not match `definition` or the fact metadata
/// cannot be encoded.
pub fn prepare_tool_policy(
    request: &ToolPreparationRequest,
    definition: &ToolDefinition,
    preparation: ToolPolicyPreparation,
) -> Result<ToolPreparationResponse, String> {
    if request.invocation.tool_name != definition.name {
        return Err(format!(
            "tool not found during preparation: {}",
            request.invocation.tool_name
        ));
    }
    let descriptor = preparation.descriptor;
    let metadata = ToolPolicyAuthorizationMetadata {
        requires_permission: preparation.requires_permission,
        aliases: preparation.identity.aliases,
        compatibility_aliases: preparation.identity.compatibility_aliases,
        capabilities: preparation.identity.capabilities,
        permission_category: preparation.identity.permission_category,
        operation: preparation.operation,
    };
    Ok(ToolPreparationResponse {
        authorization: vec![ToolAuthorizationFact {
            namespace: TOOL_POLICY_AUTHORIZATION_NAMESPACE.to_string(),
            schema_version: TOOL_POLICY_AUTHORIZATION_SCHEMA_VERSION,
            action: TOOL_POLICY_AUTHORIZATION_ACTION_INVOKE.to_string(),
            resource: Some(definition.name.clone()),
            metadata: serde_json::to_value(metadata).map_err(|error| error.to_string())?,
        }],
        descriptor,
    })
}

/// Decode and validate the standard owner-produced agent policy fact.
///
/// # Errors
///
/// Returns an error when the fact is missing, duplicated, malformed, or names a different tool.
pub fn tool_policy_authorization_metadata(
    facts: &[ToolAuthorizationFact],
    tool_name: &str,
) -> Result<ToolPolicyAuthorizationMetadata, String> {
    let mut namespace_facts = facts
        .iter()
        .filter(|fact| fact.namespace == TOOL_POLICY_AUTHORIZATION_NAMESPACE);
    let first = namespace_facts
        .next()
        .ok_or_else(|| "tool owner omitted the standard policy authorization fact".to_string())?;
    if namespace_facts.next().is_some() {
        return Err("tool owner emitted duplicate standard policy authorization facts".to_string());
    }
    if first.schema_version != TOOL_POLICY_AUTHORIZATION_SCHEMA_VERSION {
        return Err(format!(
            "unsupported standard policy authorization schema version {}; expected {}",
            first.schema_version, TOOL_POLICY_AUTHORIZATION_SCHEMA_VERSION
        ));
    }
    if first.action != TOOL_POLICY_AUTHORIZATION_ACTION_INVOKE {
        return Err("standard policy authorization fact has an unsupported action".to_string());
    }
    let fact = first;
    if fact.resource.as_deref() != Some(tool_name) {
        return Err(
            "authorization fact resource does not match the correlated tool call".to_string(),
        );
    }
    serde_json::from_value(fact.metadata.clone())
        .map_err(|error| format!("invalid standard policy authorization fact: {error}"))
}

/// Request for [`OP_EVALUATE_TOOL_CALL`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvaluateToolCallRequest {
    /// Session ID executing the call.
    pub session_id: SessionId,
    /// Active agent profile ID.
    pub agent_id: String,
    /// Contributed profile the session runs under, when its active agent is one a connected
    /// application contributes (`<provider_id>.<name>`); `agent_id` is then that profile's base
    /// agent. The profile itself grants nothing: a provider may apply only allowances its own
    /// policy names for the profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_profile: Option<String>,
    /// Tool name requested by the model.
    pub tool_name: String,
    /// Tool-owner-produced operation and resources.
    pub operation: ToolPolicyOperation,
    /// Tool aliases used for profile enablement lookup.
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Whether the tool owner requires explicit permission absent a stronger decision.
    #[serde(default)]
    pub requires_permission: bool,
    /// Whether a connected client application offers this tool in the session through a claim.
    /// The claim exposes the tool; it grants no permission.
    #[serde(default)]
    pub claimed: bool,
    /// Exact pinned policy/profile identity for unattended execution. Providers must evaluate the
    /// supplied normalized operation against this identity rather than ambient later policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_profile: Option<AgentPolicyProfileIdentity>,
    /// Host current working directory for path-boundary policy checks.
    #[serde(default)]
    pub cwd: Option<String>,
    /// Fully resolved declarative configuration encoded as TOML by the client.
    ///
    /// This carries declarative config layers only. Agent-profile providers remain
    /// responsible for layering their own manifest-declared defaults beneath it and
    /// the runtime permissions state above it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_config_toml: Option<Box<String>>,
}

/// Structured shell-policy diagnostic for permission prompts, traces, and debugging.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellPolicyDiagnostic {
    /// Complete original shell source.
    pub original_source: String,
    /// Exact command subject source slice or redirection path that determined the result.
    pub subject: String,
    /// Source span for the determining subject when it came from shell syntax.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span: Option<bcode_shell_command_analysis_models::ShellSourceSpan>,
    /// Analyzed shell dialect.
    pub dialect: bcode_shell_command_analysis_models::ShellDialect,
    /// Match candidate evaluated against policy.
    pub match_candidate: String,
    /// Winning policy rule or explicit missing-rule marker.
    pub matched_rule: String,
    /// Configured rule action, distinct from final authorization.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_action: Option<AgentDecision>,
    /// `definite` or `possible`; possible restrictions conservatively retain their action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_certainty: Option<String>,
    /// Whether the subject is a command or redirection.
    pub subject_kind: ShellPolicySubjectKind,
    /// Decision for the determining command or redirection.
    pub subject_decision: AgentDecision,
    /// Aggregate shell-program decision.
    pub aggregate_decision: AgentDecision,
    /// Safe literal and broadened patterns that may be persisted from a permission prompt.
    /// Empty when the subject has no static executable identity.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remember_patterns: Vec<String>,
    /// Human-readable aggregate explanation.
    pub aggregate_reason: String,
}

/// Kind of shell-policy subject that determined an aggregate decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellPolicySubjectKind {
    /// Independently executable command leaf.
    Command,
    /// Syntax-derived filesystem redirection.
    Redirection,
}

/// Agent policy decision for a tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentDecision {
    /// Run the tool without an extra prompt.
    Allow,
    /// Ask via Bcode's normal permission prompt path.
    Ask,
    /// Deny the tool call and return the reason to the model.
    Deny,
}

/// Response returned by [`OP_EVALUATE_TOOL_CALL`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvaluateToolCallResponse {
    /// Policy decision.
    pub decision: AgentDecision,
    /// Optional user/model-facing reason.
    #[serde(default)]
    pub reason: Option<String>,
    /// Structured shell diagnostic when shell policy determined the result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<ShellPolicyDiagnostic>,
    /// A denial that holds only because the policy cannot tell exactly what the command does:
    /// a deny rule that possibly matches (its words depend on runtime values) or a command it
    /// cannot analyze, with no definite denial involved. Interactive callers ask the person
    /// instead (and permission bypass allows it), unless the agent declares itself read-only.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub uncertain: bool,
    /// Resources an asked operation reaches (the URLs it fetches), for the approval to show.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resources: Vec<String>,
    /// Choices that approve an asked operation and remember it as rules of this policy.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remember_options: Vec<bcode_session_models::PermissionRememberOption>,
}

impl EvaluateToolCallResponse {
    /// The decision interactive authorization enforces for an agent that declares itself
    /// read-only (`read_only`) or not: a denial that holds only through uncertainty asks the
    /// person instead (and permission bypass allows what would be asked), except for a
    /// read-only agent, which never runs what its policy cannot check. Definite denials stand.
    /// Unattended callers keep [`Self::decision`].
    #[must_use]
    pub const fn interactive_decision(&self, read_only: bool) -> AgentDecision {
        match (self.decision, self.uncertain, read_only) {
            (AgentDecision::Deny, true, false) => AgentDecision::Ask,
            (decision, _, _) => decision,
        }
    }
}

/// Current normalized non-secret agent policy profile identity version.
pub const AGENT_POLICY_PROFILE_IDENTITY_VERSION: u32 = 1;

/// Exact normalized policy/profile identity suitable for durable execution pinning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentPolicyProfileIdentity {
    pub version: u32,
    pub provider_id: String,
    pub profile_id: String,
    pub policy_digest_sha256: String,
}

/// Request for resolving one exact normalized policy/profile identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolveAgentPolicyProfileIdentityRequest {
    pub profile_id: String,
    /// Fully resolved declarative configuration encoded as TOML by the client.
    ///
    /// This carries declarative config layers only. Agent-profile providers remain
    /// responsible for layering their own manifest-declared defaults beneath it and
    /// the runtime permissions state above it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_config_toml: Option<Box<String>>,
}

/// Construct and validate one normalized policy/profile identity.
///
/// # Errors
///
/// Returns an error for empty provider/profile identities or a malformed SHA-256 digest.
pub fn agent_policy_profile_identity(
    provider_id: &str,
    profile_id: &str,
    policy_digest_sha256: String,
) -> Result<AgentPolicyProfileIdentity, String> {
    if provider_id.trim().is_empty()
        || profile_id.trim().is_empty()
        || policy_digest_sha256.len() != 64
        || !policy_digest_sha256
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    {
        return Err("agent policy profile identity is malformed".to_string());
    }
    Ok(AgentPolicyProfileIdentity {
        version: AGENT_POLICY_PROFILE_IDENTITY_VERSION,
        provider_id: provider_id.to_string(),
        profile_id: profile_id.to_string(),
        policy_digest_sha256,
    })
}

/// Agent policy provider status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyStatusResponse {
    /// Human-readable source label.
    pub source: String,
    /// True when the provider is using built-in fallback policy.
    pub using_default: bool,
    /// Enabled tools for the implementation/build agent after policy composition.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub build_enabled_tools: Vec<String>,
    /// Enabled tools for the planning/read-only agent after policy composition.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plan_enabled_tools: Vec<String>,
    /// Non-fatal degradation diagnostics surfaced by the policy provider.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<String>,
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_definite_denials_deny_interactively() {
        use super::AgentDecision::{Allow, Ask, Deny};
        let response = |decision, uncertain| super::EvaluateToolCallResponse {
            decision,
            reason: None,
            shell: None,
            uncertain,
            resources: Vec::new(),
            remember_options: Vec::new(),
        };
        assert_eq!(response(Deny, false).interactive_decision(false), Deny);
        assert_eq!(response(Deny, true).interactive_decision(false), Ask);
        assert_eq!(response(Allow, false).interactive_decision(false), Allow);
        assert_eq!(response(Ask, false).interactive_decision(false), Ask);
        // An agent that declares itself read-only, whatever it is called, is never relaxed.
        assert_eq!(response(Deny, true).interactive_decision(true), Deny);
        // Unattended callers still see the denial.
        assert_eq!(response(Deny, true).decision, Deny);
    }

    use super::*;

    #[test]
    fn normalized_policy_profile_identity_rejects_malformed_facts() {
        assert!(agent_policy_profile_identity("provider", "build", "a".repeat(64)).is_ok());
        assert!(agent_policy_profile_identity("", "build", "a".repeat(64)).is_err());
        assert!(agent_policy_profile_identity("provider", "", "a".repeat(64)).is_err());
        assert!(agent_policy_profile_identity("provider", "build", "A".repeat(64)).is_err());
    }

    #[test]
    fn standard_policy_preparation_preserves_owner_descriptor() {
        let definition = ToolDefinition {
            name: "owner.tool".to_owned(),
            description: "fixture".to_owned(),
            input_schema: serde_json::json!({"type": "object"}),
        };
        let request = ToolPreparationRequest {
            invocation: bcode_tool::ToolInvocationDescriptor {
                invocation_id: "call-1".to_owned(),
                tool_name: definition.name.clone(),
                arguments: serde_json::Value::Null,
            },
            host_context: Vec::new(),
        };
        let descriptor = serde_json::json!({"owner": "prepared"});

        let prepared = prepare_tool_policy(
            &request,
            &definition,
            ToolPolicyPreparation::read_only().with_descriptor(descriptor.clone()),
        )
        .expect("owner preparation");

        assert_eq!(prepared.descriptor, descriptor);
    }
}
