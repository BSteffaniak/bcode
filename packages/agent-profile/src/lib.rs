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
pub mod wire;

use bcode_session_models::SessionId;
use bcode_tool::{
    ToolAuthorizationFact, ToolDefinition, ToolPreparationRequest, ToolPreparationResponse,
};

/// The agent-profile contract generated from `bpdl/agent-profile.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/agent_profile.rs"));
}

/// The endpoint trait the generated client's endpoints implement.
#[cfg(not(target_arch = "wasm32"))]
pub use bmux_plugin_sdk::TypedServiceEndpoint;
/// Interface identity, operations and endpoints of `agent-profile/v1`.
pub use bpdl::agent_profile as contract;
pub use bpdl::agent_profile::{
    AgentContextRequest, AgentContextResponse, AgentDecision, AgentInfo, AgentList,
    AgentListRequest, AgentPolicyProfileIdentity, PolicyStatusResponse, PreviewCommandMatch,
    PreviewCommandRequest, PreviewCommandResponse, PreviewCommandSubject, PreviewCommandWord,
    PreviewToolApprovalsRequest, PreviewToolApprovalsResponse,
    ResolveAgentPolicyProfileIdentityRequest, SelectReadablePathsRequest,
    SelectReadablePathsResponse, ShellPolicySubjectKind, ToolApprovalLikelihood,
    ToolApprovalPreview,
};

/// Namespace for the standard owner-produced agent policy authorization fact.
pub const TOOL_POLICY_AUTHORIZATION_NAMESPACE: &str = "bcode.agent-policy.tool";

/// Current schema version for [`ToolPolicyAuthorizationMetadata`].
pub const TOOL_POLICY_AUTHORIZATION_SCHEMA_VERSION: u32 = 3;

/// Action for invoking a tool under the standard agent policy authorization fact.
pub const TOOL_POLICY_AUTHORIZATION_ACTION_INVOKE: &str = "invoke";

/// The [`ToolPolicyOperation::Write`] category that the write rules and the edit rules judge
/// together. The stricter of the rules that match a path decides.
pub const WRITE_AND_EDIT_CATEGORY: &str = "write_and_edit";

/// Tool-owner-produced agent policy operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolPolicyOperation {
    /// Evaluate shell command policy using owner-produced structured analysis.
    Command {
        /// Original command. Policy denies the call when it is missing or differs from the
        /// analyzed source.
        command: Option<String>,
        /// Effective execution working directory when the tool call overrides the session
        /// workspace (relative to `cwd` or absolute). Policy still evaluates confinement
        /// against the session `cwd`.
        working_directory: Option<String>,
        /// Complete or explicitly incomplete analysis produced by the shell owner.
        analysis: Option<bcode_shell_command_analysis_models::ShellAnalysis>,
        /// Fatal owner-side analysis failure. Exactly one of `analysis` or `analysis_error` is
        /// expected for a well-formed shell authorization fact.
        analysis_error: Option<bcode_shell_command_analysis_models::ShellAnalysisError>,
    },
    /// Evaluate web policy for an owner-extracted URL. Without one, web rules are matched against
    /// `*`.
    Web { url: Option<String> },
    /// Evaluate read policy for owner-extracted paths. With none, no read rule applies.
    Read { paths: Vec<String> },
    /// Read output that Bcode saved for the call's own session. Read rules apply to the paths,
    /// the rule for external directories does not. The tool owner checks that the paths, with
    /// links resolved, lie in the session's artifact directory.
    ReadSessionArtifact { paths: Vec<String> },
    /// Evaluate read policy for a search below owner-extracted directories, whose results nobody
    /// filters: a rule that can deny something below one denies the search, and one that can ask
    /// about something asks. Without any path, the search may reach every file.
    Search { paths: Vec<String> },
    /// Evaluate write/edit policy for owner-extracted paths.
    Write {
        paths: Vec<String>,
        /// Selects the rules that apply: `edit` for the edit rules, [`WRITE_AND_EDIT_CATEGORY`] for
        /// both the write and the edit rules, any other value for the write rules.
        category: String,
    },
    /// Literal, non-shell process execution. The executable has its own `process.<name>`
    /// tool selector; argv never becomes shell text or grants resource access.
    ///
    /// Policy denies an executable file name that is not ASCII alphanumerics or `._-`, more than
    /// 256 arguments, an argument over 16 KiB or containing NUL, and more than 24 read paths,
    /// write paths and URLs in total.
    Process {
        executable: String,
        arguments: Vec<String>,
        working_directory: Option<String>,
        read_paths: Vec<String>,
        write_paths: Vec<String>,
        network_urls: Vec<String>,
    },
    /// All resource operations must be authorized. Policy rejects nested compounds, an empty list
    /// and more than 32 operations.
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
    ///
    /// The default agents plugin allows `Read` and `ReadOnly` operations that no rule restricts
    /// even when this is set.
    pub requires_permission: bool,
    /// Owner-declared policy identity.
    pub identity: ToolPolicyIdentity,
    /// Owner-extracted operation and resources.
    pub operation: ToolPolicyOperation,
    /// Opaque tool-owner invocation descriptor.
    pub descriptor: serde_json::Value,
    /// What the invocation does, in one sentence for the person who is asked to permit it. No
    /// policy decision reads it.
    pub summary: Option<String>,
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
            summary: None,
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

    /// Say what the invocation does, for the person who is asked to permit it.
    #[must_use]
    pub fn with_summary(mut self, summary: impl Into<String>) -> Self {
        self.summary = Some(summary.into());
        self
    }

    /// Create an explicitly permission-free read-only policy.
    #[must_use]
    pub fn read_only() -> Self {
        Self::new(false, ToolPolicyOperation::ReadOnly)
    }
}

/// Tool-owner-produced metadata that agent, skill and turn tool policies evaluate.
#[derive(Debug, Clone, PartialEq, Eq)]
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
    /// What the invocation does, in one sentence for the person who is asked to permit it. No
    /// policy decision reads it.
    pub summary: Option<String>,
}

impl ToolPolicyAuthorizationMetadata {
    /// Return whether this operation is read-only.
    ///
    /// Only `Web`, `Read`, `ReadSessionArtifact`, `Search` and `ReadOnly` count; a `Compound` does not, whatever it contains.
    #[must_use]
    pub const fn is_read_only(&self) -> bool {
        matches!(
            self.operation,
            ToolPolicyOperation::Web { .. }
                | ToolPolicyOperation::Read { .. }
                | ToolPolicyOperation::ReadSessionArtifact { .. }
                | ToolPolicyOperation::Search { .. }
                | ToolPolicyOperation::ReadOnly
        )
    }

    /// Return a stable operation class for diagnostics and tracing.
    #[must_use]
    pub const fn operation_name(&self) -> &'static str {
        match self.operation {
            ToolPolicyOperation::Command { .. } => "command",
            ToolPolicyOperation::Web { .. } => "web",
            ToolPolicyOperation::Read { .. } | ToolPolicyOperation::ReadSessionArtifact { .. } => {
                "read"
            }
            ToolPolicyOperation::Search { .. } => "search",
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
        ToolPolicyPreparation::new(requires_permission, operation).with_identity(identity),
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
        summary: preparation.summary,
    };
    Ok(ToolPreparationResponse {
        authorization: vec![ToolAuthorizationFact {
            namespace: TOOL_POLICY_AUTHORIZATION_NAMESPACE.to_string(),
            schema_version: TOOL_POLICY_AUTHORIZATION_SCHEMA_VERSION,
            action: TOOL_POLICY_AUTHORIZATION_ACTION_INVOKE.to_string(),
            resource: Some(definition.name.clone()),
            metadata: serde_json::to_value(contract::ToolPolicyAuthorizationMetadata::from(
                metadata,
            ))
            .map_err(|error| error.to_string())?,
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
    serde_json::from_value::<contract::ToolPolicyAuthorizationMetadata>(fact.metadata.clone())
        .map(Into::into)
        .map_err(|error| format!("invalid standard policy authorization fact: {error}"))
}

/// Asks whether a tool call may run under an agent profile (`evaluate-tool-call`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvaluateToolCallRequest {
    /// Session ID executing the call.
    pub session_id: SessionId,
    /// Active agent profile ID.
    pub agent_id: String,
    /// Contributed profile the session runs under, when its active agent is one a connected
    /// application contributes (`<provider_id>.<name>`); `agent_id` is then that profile's base
    /// agent. The profile itself grants nothing: a provider may apply only allowances its own
    /// policy names for the profile.
    pub client_profile: Option<String>,
    /// Tool name requested by the model.
    pub tool_name: String,
    /// Tool-owner-produced operation and resources.
    pub operation: ToolPolicyOperation,
    /// Tool aliases used for profile enablement lookup.
    pub aliases: Vec<String>,
    /// Whether the tool owner requires explicit permission absent a stronger decision.
    pub requires_permission: bool,
    /// Whether a connected client application offers this tool in the session through a claim.
    ///
    /// The claim exposes the tool and adds no permission rule. The default agents plugin does not
    /// ask about a claimed mutating call without `requires_permission`, though: it expects the
    /// application to confirm the call.
    pub claimed: bool,
    /// Exact pinned policy/profile identity for unattended execution. Providers must evaluate the
    /// supplied normalized operation against this identity rather than ambient later policy.
    pub policy_profile: Option<AgentPolicyProfileIdentity>,
    /// Host current working directory for path-boundary policy checks. The default agents plugin
    /// answers `ask` to a request without it.
    pub cwd: Option<String>,
    /// Explicit Git worktree directory assigned to this session when `cwd` is the main checkout.
    /// Verified in both directions against `cwd/.git/worktrees`; absent means only `cwd` itself
    /// counts as inside the workspace.
    pub authorized_worktree: Option<String>,
    /// Fully resolved declarative configuration encoded as TOML by the client.
    ///
    /// This carries declarative config layers only. Agent-profile providers remain
    /// responsible for layering their own manifest-declared defaults beneath it and
    /// the runtime permissions state above it.
    pub effective_config_toml: Option<Box<String>>,
}

/// Structured shell-policy diagnostic for permission prompts, traces, and debugging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellPolicyDiagnostic {
    /// Complete original shell source.
    pub original_source: String,
    /// Exact command subject source slice or redirection path that determined the result.
    pub subject: String,
    /// Source span for the determining subject when it came from shell syntax.
    pub span: Option<bcode_shell_command_analysis_models::ShellSourceSpan>,
    /// Analyzed shell dialect.
    pub dialect: bcode_shell_command_analysis_models::ShellDialect,
    /// Match candidate evaluated against policy.
    pub match_candidate: String,
    /// Winning command rule, or text that is no configured pattern when something else decided,
    /// such as `<missing-rule>` when none matches or `redirection:<path>` for a redirection.
    pub matched_rule: String,
    /// Action of the winning rule, or the fallback action when none matches; distinct from final
    /// authorization.
    pub rule_action: Option<AgentDecision>,
    /// `definite` or `possible`; possible restrictions conservatively retain their action.
    pub match_certainty: Option<String>,
    /// Whether the subject is a command or redirection.
    pub subject_kind: ShellPolicySubjectKind,
    /// Decision for the determining command or redirection.
    pub subject_decision: AgentDecision,
    /// Aggregate shell-program decision.
    pub aggregate_decision: AgentDecision,
    /// Safe literal and broadened patterns that may be persisted from a permission prompt.
    /// Empty when the subject has no static executable identity, is a redirection, or is a
    /// command with assignments.
    pub remember_patterns: Vec<String>,
    /// Human-readable aggregate explanation.
    pub aggregate_reason: String,
}

/// The policy decision for one tool call (`evaluate-tool-call`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvaluateToolCallResponse {
    /// Policy decision.
    pub decision: AgentDecision,
    /// Optional user/model-facing reason.
    pub reason: Option<String>,
    /// Structured shell diagnostic when shell policy determined the result.
    pub shell: Option<ShellPolicyDiagnostic>,
    /// The policy cannot tell for certain, so only a person answers, not an approval given
    /// beforehand. Either of:
    ///
    /// * A denial that holds only because the policy cannot tell exactly what the command does: a
    ///   deny rule that possibly matches (its words depend on runtime values) or a command it
    ///   cannot analyze, with no definite denial involved. Interactive callers ask the person
    ///   instead (and permission bypass allows it), unless the agent declares itself read-only.
    /// * A question that is asked because of [`Self::configuration_problem`].
    pub uncertain: bool,
    /// Resources an asked operation reaches (the URLs it fetches), for the approval to show.
    pub resources: Vec<String>,
    /// Choices that approve an asked operation and remember it as rules of this policy.
    pub remember_options: Vec<bcode_session_models::PermissionRememberOption>,
    /// The agent's permissions say that nobody is there to answer (`refuse_instead_of_asking`).
    /// `decision` is then never `ask` and `uncertain` is never set, and a caller with a reason of
    /// its own to ask refuses the call instead (see [`refusal_without_asking`]).
    pub never_asks: bool,
    /// The denial stands in for a question that a rule or default asks for certain, and only
    /// `never_asks` made it a denial. Not set for a denial that holds through uncertainty.
    pub would_ask: bool,
    /// Why a part of the permission configuration cannot be read, when one cannot. Calls that
    /// change something then ask, whatever the readable part allows, and so do those that only
    /// read when the entry could forbid reading. [`Self::uncertain`] is set for them, and with
    /// [`Self::never_asks`] they are denied without [`Self::would_ask`]: no approval given
    /// beforehand answers that question.
    pub configuration_problem: Option<String>,
}

/// What a refusal without a question means for the agent's next step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaskedCall {
    /// The question was about these arguments, so others may be allowed.
    ThisForm,
    /// The question does not depend on how the call is written.
    Unavailable,
}

/// The refusal the agent sees when its permissions say that nobody is there to answer. `why` says
/// which rule asks or what could not be judged, and `call` whether another form can help.
///
/// It keeps the `permission denied` prefix that result classifiers know.
#[must_use]
pub fn refusal_without_asking(why: &str, call: UnaskedCall) -> String {
    let next = match call {
        UnaskedCall::ThisForm => {
            "Another form of this command or call may be allowed; use one instead of waiting for \
             an approval"
        }
        UnaskedCall::Unavailable => {
            "This call is not available to you in any form; go on without it instead of waiting for \
             an approval"
        }
    };
    format!(
        "permission denied without asking, because nobody is there to answer: {}. {next}",
        why.trim().trim_end_matches('.')
    )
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

/// Construct and validate one normalized policy/profile identity.
///
/// # Errors
///
/// Returns an error for a blank provider or profile ID, or a digest that is not 64 lowercase hex
/// digits.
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
            never_asks: false,
            would_ask: false,
            configuration_problem: None,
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
