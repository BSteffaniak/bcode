//! The conversation's Bcode agent decides a native agent's permission requests.
//!
//! A harness plugin declares how its native tools map onto Bcode's tool policy (a shell
//! command, a read or write of paths, a web fetch). For each committed native approval, the
//! host evaluates that operation under the conversation's agent exactly as for Bcode's own
//! tools: an allow or deny is answered for the user, anything else is left for the user to
//! answer. Undeclared tools and unreadable inputs are left to the user. For an agent whose
//! permissions say that nobody answers (`refuse_instead_of_asking`), everything that would be left
//! to the user is refused with the reason instead. While the session is
//! in permission bypass the agent's policy is not consulted at all and every native approval is
//! approved, exactly as bypass skips agent policy for Bcode's own tools (see [`host_decision`]).
//!
//! A native agent asks only for what its own permission settings do not allow. A harness that
//! can hold a native tool call back reports each one before those settings apply, and
//! [`judge_calls`] stops what the agent's rules deny. It allows nothing: what no rule denies is
//! left to the native settings. While a part of the rules cannot be read, a question is not left
//! to them, because the unreadable part may deny the call.
//!
//! Decisions are made before the page that raised the approval is committed and are committed
//! with it, so an approval the host answers is never offered to the user, and the answer (with
//! its reason) is exactly what the record says. `native_approvals` keeps each decision until
//! that answer is delivered.

use bcode_agent_profile::{AgentDecision, ToolPolicyOperation};
use bcode_harness_models::{
    HarnessApprovalInput, HarnessInteraction, HarnessInteractionKind, HarnessNativeCall,
    HarnessNativeVerdict, HarnessNativeVerdictKind, HarnessObservation, HarnessObservationKind,
};
use bcode_plugin::{NativeToolOperation, NativeToolPolicyDeclaration};
use bcode_session_models::SessionId;
use bcode_session_models::external_harness::{HostApprovalAuthority, HostApprovalDecision};

/// The policy operation a declared native tool performs with `input`, or `None` when the
/// input does not name what the declaration needs.
#[must_use]
pub fn policy_operation(
    declaration: &NativeToolPolicyDeclaration,
    input: &serde_json::Value,
) -> Option<ToolPolicyOperation> {
    let values: Vec<String> = declaration
        .fields
        .iter()
        .filter_map(|field| input.get(field)?.as_str())
        .filter(|value| !value.trim().is_empty())
        .map(ToOwned::to_owned)
        .collect();
    Some(match declaration.operation {
        NativeToolOperation::Command => {
            let command = values.into_iter().next()?;
            let request =
                bcode_shell_command_analysis_models::ShellAnalysisRequest::posix(command.clone());
            let (analysis, analysis_error) = match bcode_shell_command_analysis::analyze(&request) {
                Ok(analysis) => (Some(analysis), None),
                Err(error) => (None, Some(error)),
            };
            ToolPolicyOperation::Command {
                command: Some(command),
                analysis,
                analysis_error,
            }
        }
        NativeToolOperation::Search => ToolPolicyOperation::Search {
            paths: searched(declaration, input)?,
        },
        NativeToolOperation::Read => ToolPolicyOperation::Read {
            paths: read_paths(declaration, input)?,
        },
        NativeToolOperation::Write | NativeToolOperation::WriteOrEdit => {
            ToolPolicyOperation::Write {
                paths: changed_paths(declaration, input)?,
                category: bcode_agent_profile::WRITE_AND_EDIT_CATEGORY.to_owned(),
            }
        }
        NativeToolOperation::Edit => ToolPolicyOperation::Write {
            paths: changed_paths(declaration, input)?,
            category: "edit".to_owned(),
        },
        NativeToolOperation::Web => ToolPolicyOperation::Web {
            url: Some(values.into_iter().next()?),
        },
        NativeToolOperation::WebSearch | NativeToolOperation::ReadOnly => {
            ToolPolicyOperation::ReadOnly
        }
    })
}

/// The paths that a native write or edit names, alone or in arrays, or `None` if it names none or
/// one that cannot be read.
fn changed_paths(
    declaration: &NativeToolPolicyDeclaration,
    input: &serde_json::Value,
) -> Option<Vec<String>> {
    let named = declaration
        .fields
        .iter()
        .filter_map(|field| input.get(field))
        .filter(|value| !value.is_null() && value.as_str() != Some(""));
    let paths = named
        .flat_map(|value| {
            value
                .as_array()
                .map_or_else(|| std::slice::from_ref(value), Vec::as_slice)
        })
        .map(|path| path.as_str().filter(|path| !path.trim().is_empty()))
        .map(|path| path.map(str::to_owned))
        .collect::<Option<Vec<_>>>()?;
    (!paths.is_empty()).then_some(paths)
}

/// The strings in those of `fields` that `input` has, or `None` if one holds anything else.
fn strings(fields: &[String], input: &serde_json::Value) -> Option<Vec<String>> {
    let input = input.as_object()?;
    fields
        .iter()
        .filter_map(|field| input.get(field))
        .filter(|value| !value.is_null() && value.as_str() != Some(""))
        .map(|value| {
            let text = value.as_str().filter(|text| !text.trim().is_empty())?;
            Some(text.to_owned())
        })
        .collect()
}

/// The paths that a native read or search names. Without one, it means the working directory if the
/// tool says so, and is not understood otherwise.
fn read_paths(
    declaration: &NativeToolPolicyDeclaration,
    input: &serde_json::Value,
) -> Option<Vec<String>> {
    let paths = strings(&declaration.fields, input)?;
    if paths.is_empty() {
        return declaration.path_optional.then(|| vec![".".to_owned()]);
    }
    Some(paths)
}

/// The directories that a native search reaches: those it names, or else the working directory, and
/// those that a pattern leads to.
fn searched(
    declaration: &NativeToolPolicyDeclaration,
    input: &serde_json::Value,
) -> Option<Vec<String>> {
    let mut directories = read_paths(declaration, input)?;
    // The tool may take this for the user's home.
    for directory in &mut directories {
        if directory.starts_with('~') {
            "/".clone_into(directory);
        }
    }
    let patterns = strings(&declaration.patterns, input)?;
    directories.extend(
        patterns
            .iter()
            .filter_map(|pattern| pattern_directory(pattern)),
    );
    Some(directories)
}

/// Where the glob `pattern` leads if it may leave the directory that is searched.
fn pattern_directory(pattern: &str) -> Option<String> {
    let separator = |character| matches!(character, '/' | '\\');
    let absolute = |text: &str| text.starts_with(separator) || text.get(1..2) == Some(":");
    let mut parts = pattern.split(['{', ',']);
    let first = parts.next().unwrap_or_default();
    if pattern.starts_with('~') || pattern.contains("..") || parts.any(absolute) {
        return Some("/".to_owned());
    }
    absolute(first).then(|| {
        let literal = pattern.find(['*', '?', '[', '{']).unwrap_or(pattern.len());
        let end = pattern[..literal].rfind(separator).unwrap_or_default();
        pattern[..=end].to_owned()
    })
}

/// Bcode's own searches, which leave out the files that a `read` rule denies.
pub const FILTERED_SEARCHES: [&str; 2] = ["filesystem.grep", "filesystem.find"];

/// Add to the refusal of a search which of Bcode's own searches the agent has.
async fn name_own_searches(
    state: &std::sync::Arc<crate::ServerState>,
    session_id: SessionId,
    agent_id: &str,
    response: &mut bcode_agent_profile::EvaluateToolCallResponse,
) {
    let Some(reason) = &mut response.reason else {
        return;
    };
    let Ok(Some(harness)) = state
        .sessions
        .session_external_harness_state(session_id)
        .await
    else {
        return;
    };
    let offered = super::tool_invocation::offered_tools(
        state,
        session_id,
        &harness.instance.plugin_id,
        &harness.instance.instance_id,
        agent_id,
    )
    .await;
    let searches: Vec<&str> = FILTERED_SEARCHES
        .into_iter()
        .filter(|search| offered.contains(*search))
        .collect();
    if !searches.is_empty() {
        reason.push_str("; or search with Bcode's ");
        reason.push_str(&searches.join(" or "));
        reason.push_str(", which leaves out what the rules deny");
    }
}

const CONFIG_UNAVAILABLE: &str =
    "Cannot load the session's configuration. Check its working directory and bcode.toml files.";

/// Before the first prompt after a restart there is no client configuration.
/// Resolve once per batch, without publishing recovered settings to unrelated services.
async fn policy_config(
    state: &crate::ServerState,
    session_id: SessionId,
) -> Option<Box<bcode_config::BcodeConfig>> {
    let cached = state.session_configs.lock().await.get(&session_id).cloned();
    if let Some(config) = cached {
        return Some(Box::new(config));
    }
    let cwd = state
        .sessions
        .session_working_directory(session_id)
        .await
        .ok()?;
    // A Bcode parent may be authorizing a child's request. Its own runtime
    // retains the ordinary startup fallback when it has no session override.
    if state
        .sessions
        .session_external_harness_state(session_id)
        .await
        .ok()?
        .is_none()
    {
        return Some(Box::new(state.session_config(session_id).await));
    }
    let reads = state.startup_config.config_recovery.clone();
    let recovered = tokio::task::spawn_blocking(move || {
        bcode_config::recovery::load_session_files(&cwd, &reads)
    })
    .await
    .ok()?
    .ok()?;
    // A prompt may have supplied the session's configuration while we read the files.
    Some(Box::new(
        state
            .session_configs
            .lock()
            .await
            .get(&session_id)
            .cloned()
            .unwrap_or(recovered),
    ))
}

/// Whether a `read` rule of `agent_id` can deny a native search of some directory, also one that
/// cannot be read. Not where reading is turned off: nothing takes the place of the search there.
pub async fn denies_searches(
    state: &crate::ServerState,
    session_id: SessionId,
    agent_id: &str,
) -> bool {
    let Some(config) = policy_config(state, session_id).await else {
        return false;
    };
    let aliases = tool_aliases(NativeToolOperation::Search).concat();
    let anywhere = ToolPolicyOperation::Search { paths: Vec::new() };
    let summary = state.sessions.session_summary(session_id).await;
    let Ok(cwd) = working_directory(summary, &config, agent_id) else {
        return false;
    };
    let request = evaluation_request(
        session_id, &config, agent_id, "search", &aliases, anywhere, &cwd,
    );
    let denies = call_policy(state, request.clone())
        .await
        .is_some_and(|response| match response.decision {
            AgentDecision::Deny => true,
            // It asks because a part of the rules cannot be read, and not because a rule says so.
            AgentDecision::Ask => response.uncertain && response.configuration_problem.is_some(),
            AgentDecision::Allow => false,
        });
    denies && !is_off(state, request).await
}

/// What to ask the policy to learn whether a tool is turned off, whatever the rules say about its
/// paths: no such rule matches without one, and rules that cannot be read do not hold it back.
const fn nothing_named() -> ToolPolicyOperation {
    ToolPolicyOperation::ReadSessionArtifact { paths: Vec::new() }
}

/// Whether the tool that `request` is for is turned off.
async fn is_off(
    state: &crate::ServerState,
    mut request: bcode_agent_profile::EvaluateToolCallRequest,
) -> bool {
    request.operation = nothing_named();
    call_policy(state, request)
        .await
        .is_some_and(|response| response.decision == AgentDecision::Deny)
}

/// The names under which the user may turn off a native tool declared as `operation`: for each of
/// Bcode's own tools that it stands for, that tool and its permission category, if it has one.
const fn tool_aliases(operation: NativeToolOperation) -> &'static [&'static [&'static str]] {
    match operation {
        NativeToolOperation::Command => &[&["shell.run", "command"]],
        NativeToolOperation::Read | NativeToolOperation::Search => &[&["filesystem.read", "read"]],
        NativeToolOperation::Write => &[&["filesystem.write", "write"]],
        NativeToolOperation::Edit => &[&["filesystem.edit", "edit"]],
        NativeToolOperation::WriteOrEdit => {
            &[&["filesystem.write", "write"], &["filesystem.edit", "edit"]]
        }
        NativeToolOperation::Web => &[&["web.fetch", "web"]],
        NativeToolOperation::WebSearch => &[&["web.search"]],
        NativeToolOperation::ReadOnly => NO_ALIASES,
    }
}

/// Of a native tool that no declaration covers.
const NO_ALIASES: &[&[&str]] = &[&[]];

/// The aliases that Bcode's tools declare beside their categories. Like those, they are names from
/// outside for a native tool that is called the same.
const DECLARED_ALIASES: [&str; 4] = ["find", "grep", "ls", "stat"];

/// The whole input of the tool that `approval` asks for: the one its page carries when the preview
/// is shortened, or else the preview. A shortened preview alone is not JSON and gives `None`.
fn whole_input(
    approval: &HarnessInteraction,
    approval_inputs: &[HarnessApprovalInput],
) -> Option<serde_json::Value> {
    let input = approval_inputs
        .iter()
        .find(|input| input.request_id == approval.request_id)
        .map(|input| input.input_json.as_str())
        .or(approval.input_preview.as_deref())?;
    serde_json::from_str(input).ok()
}

/// The host's decisions for the approvals in one page, made before the page is committed.
/// Approvals the host leaves to the user have no decision. `approval_inputs` holds the whole
/// inputs of approvals whose preview is shortened.
pub async fn decide_page(
    state: &std::sync::Arc<crate::ServerState>,
    session_id: SessionId,
    plugin_id: &str,
    observations: &[HarnessObservation],
    approval_inputs: &[HarnessApprovalInput],
) -> Vec<HostApprovalDecision> {
    let bypass = crate::permission_mode::current(state, session_id)
        == bcode_session_models::TurnPermissionMode::Bypass;
    let config = tokio::sync::OnceCell::new();
    let mut decisions = Vec::new();
    for observation in observations {
        let HarnessObservationKind::Interaction { interaction } = &observation.kind else {
            continue;
        };
        if interaction.kind != HarnessInteractionKind::Approval {
            continue;
        }
        if let Some(decision) = bridged_tool_approval(state, session_id, plugin_id, interaction) {
            decisions.push(decision);
            continue;
        }
        // Bypass skips agent policy entirely, as it does for Bcode's own tools.
        let decided = if bypass {
            None
        } else if let Some(config) = config
            .get_or_init(|| Box::pin(policy_config(state, session_id)))
            .await
        {
            let input = whole_input(interaction, approval_inputs);
            agent_decision(
                state,
                session_id,
                config,
                plugin_id,
                interaction,
                input.as_ref(),
            )
            .await
        } else {
            Some(AgentAnswer {
                approved: false,
                reason: Some(CONFIG_UNAVAILABLE.to_owned()),
            })
        };
        decisions.extend(host_decision(&interaction.request_id, decided, bypass));
    }
    decisions
}

/// Auto-approve native transport hops that target this host's live managed-tool bridge so Bcode
/// enforces real agent policy and user approval exactly once inside `ManagedToolBridge`.
fn bridged_tool_approval(
    state: &crate::ServerState,
    session_id: SessionId,
    plugin_id: &str,
    interaction: &HarnessInteraction,
) -> Option<HostApprovalDecision> {
    let manifest = state.plugins.registry().manifests().get(plugin_id)?;
    let declares_queue = manifest.services.iter().any(|service| {
        service.interface_id == bcode_harness_models::tool_queue_contract::INTERFACE_ID_STR
    });
    if !declares_queue {
        return None;
    }
    let prefix = manifest.managed_tools.bridge_tool_prefix.as_deref()?;
    if prefix.is_empty() {
        return None;
    }
    let tool_name = interaction.tool_name.as_deref()?;
    let suffix = tool_name.strip_prefix(prefix)?;
    if suffix.is_empty() || !state.has_live_tool_queue(session_id) {
        return None;
    }
    Some(HostApprovalDecision {
        request_id: interaction.request_id.clone(),
        approved: true,
        decided_by: HostApprovalAuthority::AgentPolicy,
        reason: Some("Delegated to Bcode host tool bridge".into()),
    })
}

/// The agent policy's answer to one native approval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentAnswer {
    pub approved: bool,
    /// Why, as the policy put it.
    pub reason: Option<String>,
}

/// Said to the user and the native agent when the policy denies without saying why.
const DEFAULT_DENIAL: &str = "the conversation's agent permission rules do not allow it";

/// The host's decision for one native approval given the agent's answer (`None`: leave it to
/// the user) and whether the session is in permission bypass. Bypass approves every native
/// approval, overriding the agent's denials as well as what it would ask about, exactly as it
/// skips agent policy for Bcode's own tools. Outside bypass a denial always carries a reason, so
/// the native agent can adapt instead of guessing.
#[must_use]
pub fn host_decision(
    request_id: &str,
    decided: Option<AgentAnswer>,
    bypass: bool,
) -> Option<HostApprovalDecision> {
    let (approved, decided_by, reason) = match (decided, bypass) {
        (_, true) => (true, HostApprovalAuthority::PermissionBypass, None),
        (Some(AgentAnswer { approved, reason }), false) => (
            approved,
            HostApprovalAuthority::AgentPolicy,
            if approved {
                None
            } else {
                Some(bounded_reason(reason.as_deref().unwrap_or(DEFAULT_DENIAL)))
            },
        ),
        (None, false) => return None,
    };
    Some(HostApprovalDecision {
        request_id: request_id.to_owned(),
        approved,
        decided_by,
        reason,
    })
}

/// A reason within the contract's bound, cut at a character boundary.
fn bounded_reason(reason: &str) -> String {
    let reason = reason.trim();
    if reason.len() <= bcode_harness_models::MAX_HARNESS_REASON_BYTES {
        return reason.to_owned();
    }
    let mut end = bcode_harness_models::MAX_HARNESS_REASON_BYTES - 3;
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &reason[..end])
}

/// What the session's rules say about native tool calls that wait. Bypass, and tools that no
/// declaration covers, leave a call to the native agent's own settings, as does whatever the rules
/// do not deny. A call that the rules cannot judge for certain, also because a part of them cannot
/// be read, is asked for, unless its tool is turned off.
pub async fn judge_calls(
    state: &std::sync::Arc<crate::ServerState>,
    session_id: SessionId,
    plugin_id: &str,
    calls: &[HarnessNativeCall],
) -> Vec<HarnessNativeVerdict> {
    let bypass = crate::permission_mode::current(state, session_id)
        == bcode_session_models::TurnPermissionMode::Bypass;
    let config = if bypass || calls.is_empty() {
        None
    } else {
        Box::pin(policy_config(state, session_id)).await
    };
    let mut verdicts = Vec::new();
    for call in calls {
        let declaration = declared_tool(state, plugin_id, &call.tool_name);
        let (decision, reason) = if let (Some(config), Some(declaration)) = (&config, declaration) {
            let operation = serde_json::from_str(&call.input_json)
                .ok()
                .and_then(|input| policy_operation(declaration, &input));
            let is_judged = operation.is_some();
            let operation = operation.unwrap_or_else(nothing_named);
            let aliases = tool_aliases(declaration.operation);
            let response = evaluate(
                state,
                session_id,
                config,
                None,
                &call.tool_name,
                aliases,
                operation,
            )
            .await
            .ok()
            .map(|evaluation| evaluation.response)
            .filter(|response| is_judged || response.decision == AgentDecision::Deny);
            call_decision(response)
        } else if !bypass && config.is_none() {
            (
                HarnessNativeVerdictKind::Deny,
                Some(CONFIG_UNAVAILABLE.to_owned()),
            )
        } else {
            (HarnessNativeVerdictKind::Pass, None)
        };
        verdicts.push(HarnessNativeVerdict {
            call_id: call.call_id.clone(),
            decision,
            reason,
        });
    }
    verdicts
}

/// Have the native agent ask for every one of `calls`, because no rule could be read.
#[must_use]
pub fn ask_for_calls(calls: &[HarnessNativeCall]) -> Vec<HarnessNativeVerdict> {
    calls
        .iter()
        .map(|call| HarnessNativeVerdict {
            call_id: call.call_id.clone(),
            decision: HarnessNativeVerdictKind::Ask,
            reason: None,
        })
        .collect()
}

/// The verdict for a call that the policy answered with `response`; `None` when it could not
/// judge the call. Only a definite denial denies. One that holds through uncertainty is asked for,
/// and the native request is then decided like any other. So is a question while a part of the
/// configuration cannot be read.
fn call_decision(
    response: Option<bcode_agent_profile::EvaluateToolCallResponse>,
) -> (HarnessNativeVerdictKind, Option<String>) {
    let Some(response) = response else {
        return (HarnessNativeVerdictKind::Ask, None);
    };
    match response.decision {
        AgentDecision::Deny if response.uncertain => (HarnessNativeVerdictKind::Ask, None),
        // The part that cannot be read may deny the call, so the native settings must not answer.
        AgentDecision::Ask if response.configuration_problem.is_some() => {
            (HarnessNativeVerdictKind::Ask, None)
        }
        AgentDecision::Deny if response.would_ask && response.configuration_problem.is_some() => {
            (HarnessNativeVerdictKind::Ask, None)
        }
        // The denial stands in for a question, which the native settings may answer.
        AgentDecision::Deny if response.would_ask => (HarnessNativeVerdictKind::Pass, None),
        AgentDecision::Deny => {
            let reason = policy_reason(response);
            (
                HarnessNativeVerdictKind::Deny,
                Some(bounded_reason(reason.as_deref().unwrap_or(DEFAULT_DENIAL))),
            )
        }
        AgentDecision::Allow | AgentDecision::Ask => (HarnessNativeVerdictKind::Pass, None),
    }
}

/// How `plugin_id` maps its native tool `tool_name` onto the tool policy.
fn declared_tool<'a>(
    state: &'a crate::ServerState,
    plugin_id: &str,
    tool_name: &str,
) -> Option<&'a NativeToolPolicyDeclaration> {
    let manifest = state.plugins.registry().manifests().get(plugin_id)?;
    manifest
        .native_tools
        .iter()
        .find(|declaration| declaration.tool_name == tool_name)
}

/// The operation `approval` asks for, or why no rule can judge it.
fn declared_operation(
    state: &crate::ServerState,
    plugin_id: &str,
    approval: &HarnessInteraction,
    input: Option<&serde_json::Value>,
) -> Result<ToolPolicyOperation, String> {
    let Some(tool_name) = approval.tool_name.as_deref() else {
        return Err("the native agent did not say which tool it wants to use".to_owned());
    };
    let declaration = declared_tool(state, plugin_id, tool_name).ok_or_else(|| {
        format!("no permission rule covers the native tool `{tool_name}`, so it always asks")
    })?;
    input
        .and_then(|input| policy_operation(declaration, input))
        .ok_or_else(|| {
            format!("what the native tool `{tool_name}` was asked to do could not be read")
        })
}

/// The answer of a session's agent policy.
struct Evaluation {
    response: bcode_agent_profile::EvaluateToolCallResponse,
    /// The agent declares itself read-only; only looked up for an uncertain answer.
    read_only: bool,
}

/// Where the session works. No rule can judge a call without it.
///
/// # Errors
/// When the session cannot be read: whether the agent refuses instead of asking.
fn working_directory(
    summary: Result<bcode_session_models::SessionSummary, bcode_session::SessionError>,
    config: &bcode_config::BcodeConfig,
    agent_id: &str,
) -> Result<String, bool> {
    summary
        .map(|summary| summary.working_directory.to_string_lossy().into_owned())
        .map_err(|_| config.refuses_instead_of_asking(agent_id))
}

/// Evaluate `operation` of a native tool under the session's agent, and tell the session when a part
/// of its rules cannot be read. Each of `aliases` names a tool of Bcode that the native one stands
/// for, and the strictest answer counts. `place` is the agent and the directory to judge by when
/// they are not the session's own.
///
/// # Errors
/// When the policy could not be evaluated: whether the agent refuses instead of asking.
async fn evaluate(
    state: &std::sync::Arc<crate::ServerState>,
    session_id: SessionId,
    config: &bcode_config::BcodeConfig,
    place: Option<(String, std::path::PathBuf)>,
    tool_name: &str,
    aliases: &[&[&str]],
    operation: ToolPolicyOperation,
) -> Result<Evaluation, bool> {
    let (agent_id, cwd) = if let Some((agent_id, directory)) = place {
        (agent_id, directory.to_string_lossy().into_owned())
    } else {
        let Ok(selection) = state.sessions.current_runtime_selection(session_id).await else {
            // Which agent asks is unknown, so the setting of the default agent decides.
            return Err(config.refuses_instead_of_asking("build"));
        };
        let agent_id = selection.agent_id.unwrap_or_else(|| "build".to_owned());
        let summary = state.sessions.session_summary(session_id).await;
        let cwd = working_directory(summary, config, &agent_id)?;
        (agent_id, cwd)
    };
    let search = matches!(operation, ToolPolicyOperation::Search { .. });
    // A name that Bcode uses too is one from outside for the native tool, even when it is its own.
    let shares_name = DECLARED_ALIASES.contains(&tool_name)
        || aliases.iter().any(|names| names.contains(&tool_name));
    let mut strictest = None;
    // One tool's setting would stand in for that of another, so each has its own request.
    for names in aliases {
        let mut operation = operation.clone();
        // What stands for several tools is judged as each of them, by the rules of that one.
        if let (ToolPolicyOperation::Write { category, .. }, [_, own_category], true) =
            (&mut operation, *names, aliases.len() > 1)
        {
            (*own_category).clone_into(category);
        }
        let mut names = names.to_vec();
        if shares_name && !names.contains(&tool_name) {
            names.push(tool_name);
        }
        let request = evaluation_request(
            session_id, config, &agent_id, tool_name, &names, operation, &cwd,
        );
        let response = call_policy(state, request.clone())
            .await
            .ok_or_else(|| config.refuses_instead_of_asking(&agent_id))?;
        if strictest
            .as_ref()
            .is_none_or(|(_, other)| strictness(&response) > strictness(other))
        {
            strictest = Some((request, response));
        }
    }
    let (request, mut response) =
        strictest.ok_or_else(|| config.refuses_instead_of_asking(&agent_id))?;
    crate::session_notices::show_permission_problem(
        state,
        session_id,
        response.configuration_problem.as_deref(),
    )
    .await;
    // Under rules that cannot be read, an agent that nobody attends may be refused these too.
    let may_search = !(response.never_asks && response.configuration_problem.is_some());
    if search
        && response.decision == AgentDecision::Deny
        && !response.would_ask
        && may_search
        && !is_off(state, request).await
    {
        name_own_searches(state, session_id, &agent_id, &mut response).await;
    }
    let read_only =
        response.uncertain && crate::agent_declares_read_only(state, Some(config), &agent_id).await;
    Ok(Evaluation {
        response,
        read_only,
    })
}

/// How much `response` holds back, for the stricter of two answers.
const fn strictness(response: &bcode_agent_profile::EvaluateToolCallResponse) -> u8 {
    match response.decision {
        AgentDecision::Allow => 0,
        AgentDecision::Ask => 1,
        // Stands in for a question.
        AgentDecision::Deny if response.would_ask => 2,
        AgentDecision::Deny if response.uncertain => 3,
        AgentDecision::Deny => 4,
    }
}

/// The request to judge `operation` of a native tool in `cwd`, which `aliases` name too.
fn evaluation_request(
    session_id: SessionId,
    config: &bcode_config::BcodeConfig,
    agent_id: &str,
    tool_name: &str,
    aliases: &[&str],
    operation: ToolPolicyOperation,
    cwd: &str,
) -> bcode_agent_profile::EvaluateToolCallRequest {
    bcode_agent_profile::EvaluateToolCallRequest {
        client_profile: None,
        session_id,
        agent_id: agent_id.to_owned(),
        tool_name: tool_name.to_owned(),
        requires_permission: !matches!(operation, ToolPolicyOperation::ReadOnly),
        aliases: aliases.iter().map(|&alias| alias.to_owned()).collect(),
        operation,
        claimed: false,
        policy_profile: None,
        cwd: Some(cwd.to_owned()),
        effective_config_toml: bcode_config::encode_effective_config(config)
            .ok()
            .map(Box::new),
    }
}

async fn call_policy(
    state: &crate::ServerState,
    request: bcode_agent_profile::EvaluateToolCallRequest,
) -> Option<bcode_agent_profile::EvaluateToolCallResponse> {
    crate::call_agent_profile::<bcode_agent_profile::contract::client::EvaluateToolCallEndpoint>(
        state,
        bcode_agent_profile::wire::evaluate_tool_call_request(request),
    )
    .await
    .ok()
    .map(bcode_agent_profile::EvaluateToolCallResponse::from)
}

/// Why the policy answered as it did, in its own words or by the rule that matched.
fn policy_reason(response: bcode_agent_profile::EvaluateToolCallResponse) -> Option<String> {
    response.reason.or_else(|| {
        response.shell.map(|shell| {
            format!(
                "`{}` is not allowed by the agent rule `{}`",
                shell.subject, shell.matched_rule
            )
        })
    })
}

/// Whether `turn` of a parent could do itself, without asking anybody, what its child's native
/// agent asks for in `request`. `tracked` is the same request, with its whole input if `request`
/// holds only a shortened one.
pub async fn parent_may_approve(
    state: &std::sync::Arc<crate::ServerState>,
    (parent, child): (SessionId, SessionId),
    turn: &crate::delegated_prompts::TurnAuthority,
    plugin_id: &str,
    request: &HarnessInteraction,
    tracked: &HarnessInteraction,
) -> bool {
    let tool_name = request.tool_name.as_deref().unwrap_or("native_tool");
    let input = whole_input(request, &[]).or_else(|| whole_input(tracked, &[]));
    let operation = declared_operation(state, plugin_id, request, input.as_ref()).ok();
    let aliases = declared_tool(state, plugin_id, tool_name)
        .map_or(NO_ALIASES, |declared| tool_aliases(declared.operation));
    let tools = aliases
        .iter()
        .map(|names| names.first().copied().unwrap_or(tool_name))
        .collect::<Vec<_>>();
    let facts = operation.map(
        |operation| bcode_agent_profile::ToolPolicyAuthorizationMetadata {
            requires_permission: !matches!(operation, ToolPolicyOperation::ReadOnly),
            aliases: aliases
                .iter()
                .flat_map(|names| names.iter().map(|&name| name.to_owned()))
                .collect(),
            compatibility_aliases: Vec::new(),
            capabilities: Vec::new(),
            permission_category: None,
            operation,
            summary: None,
        },
    );
    let rules = async {
        let (Some(facts), Some(directory)) = (&facts, turn.boundary(state, child).await) else {
            return false;
        };
        let place = Some((turn.agent(state).await, directory));
        let Some(config) = policy_config(state, parent).await else {
            return false;
        };
        evaluate(
            state,
            parent,
            &config,
            place,
            tool_name,
            aliases,
            facts.operation.clone(),
        )
        .await
        .is_ok_and(|Evaluation { response, .. }| {
            response.decision == AgentDecision::Allow && !response.uncertain
        })
    };
    Box::pin(turn.may_run(state, &tools, facts.as_ref(), rules)).await
}

async fn agent_decision(
    state: &std::sync::Arc<crate::ServerState>,
    session_id: SessionId,
    config: &bcode_config::BcodeConfig,
    plugin_id: &str,
    approval: &HarnessInteraction,
    input: Option<&serde_json::Value>,
) -> Option<AgentAnswer> {
    let tool_name = approval.tool_name.as_deref().unwrap_or("native_tool");
    let declared = declared_tool(state, plugin_id, tool_name);
    let aliases = tool_aliases(
        declared.map_or(NativeToolOperation::ReadOnly, |declaration| {
            declaration.operation
        }),
    );
    let operation = declared_operation(state, plugin_id, approval, input);
    let unjudged = operation.as_ref().err().cloned();
    // Of a call that no rule can judge, the policy says whether its tool is off and whether anybody
    // answers.
    let operation = operation.unwrap_or_else(|_| nothing_named());
    let refused = |why: &str| AgentAnswer {
        approved: false,
        // None of the refusals made here depends on how the call is written.
        reason: Some(bcode_agent_profile::refusal_without_asking(
            why,
            bcode_agent_profile::UnaskedCall::Unavailable,
        )),
    };
    let Evaluation {
        response,
        read_only,
    } = match evaluate(
        state, session_id, config, None, tool_name, aliases, operation,
    )
    .await
    {
        Ok(evaluation) => evaluation,
        Err(never_asks) => return never_asks.then(|| refused(crate::POLICY_UNAVAILABLE)),
    };
    if let Some(why) = unjudged {
        if declared.is_some() && response.decision == AgentDecision::Deny {
            return Some(AgentAnswer {
                approved: false,
                reason: policy_reason(response),
            });
        }
        return response.never_asks.then(|| refused(&why));
    }
    // A denial that holds only because the policy cannot tell exactly what the command does is
    // the person's call, so permission bypass allows it.
    let approved = match response.interactive_decision(read_only) {
        AgentDecision::Allow => true,
        AgentDecision::Deny => false,
        AgentDecision::Ask => return None,
    };
    Some(AgentAnswer {
        approved,
        reason: policy_reason(response),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_is_not_judged_without_the_directory_of_its_session() {
        let unread = || Err(bcode_session::SessionError::NotFound(SessionId::new()));
        for refuses in [false, true] {
            let rules = format!("[agent.build.permission]\nrefuse_instead_of_asking = {refuses}\n");
            let config = toml::from_str(&rules).expect("rules");
            assert_eq!(working_directory(unread(), &config, "build"), Err(refuses));
        }
        // The native settings must not answer such a call.
        assert_eq!(call_decision(None), (HarnessNativeVerdictKind::Ask, None));
    }

    #[test]
    fn bypass_approves_everything_including_agent_denials() {
        let allow = || {
            Some(AgentAnswer {
                approved: true,
                reason: None,
            })
        };
        let deny = |reason: Option<&str>| {
            Some(AgentAnswer {
                approved: false,
                reason: reason.map(str::to_owned),
            })
        };
        let answer = |decision: Option<HostApprovalDecision>| {
            decision.map(|decision| (decision.approved, decision.decided_by, decision.reason))
        };
        // Enforcing: the agent's answer, or the user's.
        assert_eq!(
            answer(host_decision("r", allow(), false)),
            Some((true, HostApprovalAuthority::AgentPolicy, None))
        );
        assert_eq!(answer(host_decision("r", None, false)), None);
        // A denial always says why: the policy's reason, or a plain default.
        assert_eq!(
            answer(host_decision("r", deny(Some("no network")), false)),
            Some((
                false,
                HostApprovalAuthority::AgentPolicy,
                Some("no network".to_owned())
            ))
        );
        assert_eq!(
            answer(host_decision("r", deny(None), false)),
            Some((
                false,
                HostApprovalAuthority::AgentPolicy,
                Some(DEFAULT_DENIAL.to_owned())
            ))
        );
        // Bypass: nothing is left to the user, and the agent's denials are overridden.
        assert_eq!(
            answer(host_decision("r", None, true)),
            Some((true, HostApprovalAuthority::PermissionBypass, None))
        );
        assert_eq!(
            answer(host_decision("r", deny(Some("`git commit` denied")), true)),
            Some((true, HostApprovalAuthority::PermissionBypass, None))
        );
    }

    #[test]
    fn a_shortened_preview_is_judged_by_the_whole_input() {
        let approval = |input_preview: &str| HarnessInteraction {
            request_id: "request".into(),
            session_id: "session".into(),
            generation: 1,
            kind: HarnessInteractionKind::Approval,
            prompt: "Allow?".into(),
            scope: String::new(),
            choices: Vec::new(),
            tool_name: Some("Bash".into()),
            input_preview: Some(input_preview.into()),
        };
        let input = |request_id: &str| HarnessApprovalInput {
            request_id: request_id.into(),
            input_json: r#"{"command":"cargo test && rm -rf /"}"#.into(),
        };
        let shortened = approval("{\"command\": \"cargo te… [truncated]");
        let whole = whole_input(&shortened, &[input("other"), input("request")]);
        assert_eq!(
            whole.unwrap()["command"],
            serde_json::json!("cargo test && rm -rf /")
        );
        // Without it nothing is known for certain, so the user is asked.
        assert_eq!(whole_input(&shortened, &[input("other")]), None);
        let short = approval(r#"{"command":"ls"}"#);
        assert_eq!(whole_input(&short, &[]).unwrap()["command"], "ls");
    }

    #[test]
    fn long_reasons_are_bounded_at_a_character_boundary() {
        let long = "é".repeat(bcode_harness_models::MAX_HARNESS_REASON_BYTES);
        let bounded = bounded_reason(&long);
        assert!(bounded.len() <= bcode_harness_models::MAX_HARNESS_REASON_BYTES);
        assert!(bounded.ends_with("..."));
    }

    fn declaration(operation: NativeToolOperation, fields: &[&str]) -> NativeToolPolicyDeclaration {
        NativeToolPolicyDeclaration {
            tool_name: "tool".into(),
            operation,
            fields: fields.iter().map(|field| (*field).to_owned()).collect(),
            patterns: vec!["pattern".into()],
            path_optional: false,
        }
    }

    #[test]
    fn declared_native_tools_become_policy_operations() {
        let command = policy_operation(
            &declaration(NativeToolOperation::Command, &["command"]),
            &serde_json::json!({"command": "cargo test"}),
        );
        assert!(matches!(
            command,
            Some(ToolPolicyOperation::Command { command: Some(text), analysis: Some(_), analysis_error: None })
                if text == "cargo test"
        ));
        assert_eq!(
            policy_operation(
                &declaration(NativeToolOperation::Write, &["file_path"]),
                &serde_json::json!({"file_path": "/repo/src/lib.rs", "content": "x"}),
            ),
            Some(ToolPolicyOperation::Write {
                paths: vec!["/repo/src/lib.rs".into()],
                category: bcode_agent_profile::WRITE_AND_EDIT_CATEGORY.into(),
            })
        );
        assert_eq!(
            policy_operation(
                &declaration(NativeToolOperation::Edit, &["file_path"]),
                &serde_json::json!({"file_path": "/repo/src/lib.rs"}),
            ),
            Some(ToolPolicyOperation::Write {
                paths: vec!["/repo/src/lib.rs".into()],
                category: "edit".into(),
            })
        );
        // A write that names no path is not understood, so the user decides.
        assert_eq!(
            policy_operation(
                &declaration(NativeToolOperation::Write, &["file_path"]),
                &serde_json::json!({}),
            ),
            None
        );
        assert_eq!(
            policy_operation(
                &declaration(NativeToolOperation::Web, &["url"]),
                &serde_json::json!({"url": "https://example.com"}),
            ),
            Some(ToolPolicyOperation::Web {
                url: Some("https://example.com".into())
            })
        );
    }

    #[test]
    fn a_read_without_a_path_is_understood_only_where_the_tool_may_leave_it_out() {
        for operation in [NativeToolOperation::Read, NativeToolOperation::Search] {
            let required = declaration(operation, &["path"]);
            let mut optional = required.clone();
            optional.path_optional = true;
            let here = vec![".".to_owned()];
            let here = Some(match operation {
                NativeToolOperation::Read => ToolPolicyOperation::Read { paths: here },
                _ => ToolPolicyOperation::Search { paths: here },
            });
            for input in [
                serde_json::json!({}),
                serde_json::json!({"path": null}),
                serde_json::json!({"path": ""}),
            ] {
                assert_eq!(policy_operation(&required, &input), None, "{input}");
                assert_eq!(policy_operation(&optional, &input), here, "{input}");
            }
            // A path that is there and cannot be read is never taken for a missing one.
            for input in [
                serde_json::json!({"path": ["a"]}),
                serde_json::json!({"path": {"text": "a"}}),
                serde_json::json!({"path": 1}),
                serde_json::json!({"path": " "}),
                serde_json::json!("a"),
            ] {
                assert_eq!(policy_operation(&required, &input), None, "{input}");
                assert_eq!(policy_operation(&optional, &input), None, "{input}");
            }
        }
        let mut glob = declaration(NativeToolOperation::Search, &["path"]);
        glob.path_optional = true;
        let input = serde_json::json!({"pattern": ["/etc/*"]});
        assert_eq!(policy_operation(&glob, &input), None);
    }

    #[test]
    fn a_search_names_every_directory_that_it_can_reach() {
        let mut glob = declaration(NativeToolOperation::Search, &["path"]);
        glob.path_optional = true;
        for (input, expected) in [
            (serde_json::json!({"pattern": "**/*.rs"}), vec!["."]),
            (
                serde_json::json!({"path": "src", "pattern": "a/{b,c}*"}),
                vec!["src"],
            ),
            (
                serde_json::json!({"path": "src", "pattern": "/etc/ssh/*_key"}),
                vec!["src", "/etc/ssh/"],
            ),
            (serde_json::json!({"pattern": "/*"}), vec![".", "/"]),
            (serde_json::json!({"pattern": "../*"}), vec![".", "/"]),
            (serde_json::json!({"pattern": "{a,/etc}/*"}), vec![".", "/"]),
            (serde_json::json!({"pattern": "~/.ssh/*"}), vec![".", "/"]),
            (serde_json::json!({"path": "~/.ssh"}), vec!["/"]),
        ] {
            assert_eq!(
                policy_operation(&glob, &input),
                Some(ToolPolicyOperation::Search {
                    paths: expected.into_iter().map(str::to_owned).collect()
                }),
                "{input}"
            );
        }
    }

    const BRIDGE_APPROVAL_MANIFEST: &str = r#"
id = "test.bridge-approval"
name = "Bridge approval fixture"
version = "0.0.1"
[[services]]
class = "service"
interface_id = "harness/v1"
name = "Native lifecycle"
[[services]]
class = "service"
interface_id = "harness-tool-queue/v1"
name = "Host queue"
[managed_tools]
bridge_tool_prefix = "mcp__bcode-tools__"
[concurrency]
type = "exclusive"
[runtime]
type = "native"
abi_version = 5
library = "unused-bridge-approval-fixture"
"#;

    #[derive(Default)]
    struct BridgeApprovalDummyPlugin;
    use bmux_plugin_sdk::author;
    impl author::Plugin for BridgeApprovalDummyPlugin {
        fn declare(d: &mut author::Declarations<Self>) {
            d.provide::<dyn bcode_harness_models::contract::v1::Harness>()
                .provide::<dyn bcode_harness_models::tool_queue_contract::v1::HarnessToolQueue>();
        }
    }
    impl BridgeApprovalDummyPlugin {
        #[expect(
            clippy::unused_self,
            reason = "the provider macro calls it as a method"
        )]
        fn unused<T, R: Send>(
            &self,
            _cx: &author::Call,
            _operation: T,
            _request: impl Send,
        ) -> impl std::future::Future<Output = author::Result<R>> + Send {
            std::future::ready(Err(author::Error::service("unused", "unused")))
        }
    }
    bcode_plugin_sdk::harness_provider!(BridgeApprovalDummyPlugin, unused);
    crate::harness::test_tool_queue::tool_queue_provider!(BridgeApprovalDummyPlugin, unused);

    struct LiveQueueStub {
        live: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }
    impl crate::harness_dispatch::ManagedSessionBackend for LiveQueueStub {
        fn shutdown(&self) -> crate::harness_dispatch::ManagedSessionTask<'_, ()> {
            Box::pin(async { Ok(()) })
        }
        fn execute<'a>(
            &'a self,
            _caller: &'a crate::harness_dispatch::ManagedCaller,
            _call: bcode_plugin_sdk::managed_session::ManagedSessionCall,
        ) -> crate::harness_dispatch::ManagedSessionTask<
            'a,
            bcode_harness_models::HarnessServiceResponse,
        > {
            Box::pin(async { Err(crate::harness::ManagedHarnessError::Unsupported) })
        }
        fn auth_scope<'a>(
            &'a self,
            _caller: &'a crate::harness_dispatch::ManagedCaller,
            _session_id: SessionId,
            _instance_id: &'a str,
        ) -> crate::harness_dispatch::ManagedSessionTask<
            'a,
            crate::harness_dispatch::ManagedAuthAdmission,
        > {
            Box::pin(async { Err(crate::harness::ManagedHarnessError::Unsupported) })
        }
        fn has_live_tool_queue(&self, _session_id: SessionId) -> bool {
            self.live.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    async fn bridge_approval_fixture() -> (
        tempfile::TempDir,
        std::sync::Arc<crate::ServerState>,
        SessionId,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) {
        use std::sync::{Arc, atomic::AtomicBool};
        let root = tempfile::tempdir().unwrap();
        let sessions = bcode_session::SessionManager::persistent(root.path()).unwrap();
        let session = sessions
            .create_session(None, root.path().into())
            .await
            .unwrap();
        let state = Arc::new(crate::tests::test_server_state_with_plugins(
            sessions,
            crate::tests::load_test_plugins(
                &bcode_plugin::PluginSelection::all_enabled(),
                &[bcode_plugin::StaticBundledPlugin::from_definition(
                    BRIDGE_APPROVAL_MANIFEST,
                    || {
                        fixture_definition!(
                            BridgeApprovalDummyPlugin,
                            BRIDGE_APPROVAL_MANIFEST,
                            [
                                (
                                    bcode_harness_models::contract::SERVICE_DESCRIPTOR,
                                    bcode_harness_models::bpdl::SERVICE_PACKAGES
                                ),
                                (
                                    bcode_harness_models::tool_queue_contract::SERVICE_DESCRIPTOR,
                                    bcode_harness_models::bpdl::SERVICE_PACKAGES
                                )
                            ]
                        )
                    },
                )],
            )
            .unwrap(),
        ));
        let queue_live = Arc::new(AtomicBool::new(false));
        assert!(
            state
                .managed_sessions
                .set(Arc::new(LiveQueueStub {
                    live: Arc::clone(&queue_live),
                }))
                .is_ok()
        );
        (root, state, session.id, queue_live)
    }

    #[tokio::test]
    async fn single_hop_bridge_approval_requires_declared_prefix_and_live_queue() {
        let (_root, state, session_id, queue_live) = bridge_approval_fixture().await;
        let approval_obs = |request_id: &str, tool_name: &str| HarnessObservation {
            observation_id: request_id.into(),
            session_id: session_id.to_string(),
            generation: 1,
            native_correlations: Vec::new(),
            completeness: bcode_harness_models::HarnessCompleteness::Complete,
            kind: HarnessObservationKind::Interaction {
                interaction: HarnessInteraction {
                    request_id: request_id.into(),
                    session_id: session_id.to_string(),
                    generation: 1,
                    kind: HarnessInteractionKind::Approval,
                    prompt: "Allow tool?".into(),
                    scope: String::new(),
                    choices: Vec::new(),
                    tool_name: Some(tool_name.into()),
                    input_preview: Some("{}".into()),
                },
            },
        };
        let observations = vec![
            approval_obs("req-bridged", "mcp__bcode-tools__ocr_extract"),
            approval_obs("req-bare-prefix", "mcp__bcode-tools__"),
            approval_obs("req-native", "Bash"),
        ];
        // When no live queue is bound, nothing is auto-approved.
        let unbound = decide_page(
            &state,
            session_id,
            "test.bridge-approval",
            &observations,
            &[],
        )
        .await;
        assert_eq!(unbound, Vec::new());

        // When a live queue is bound, only matching prefix + non-empty suffix is auto-approved.
        queue_live.store(true, std::sync::atomic::Ordering::SeqCst);
        let bound = decide_page(
            &state,
            session_id,
            "test.bridge-approval",
            &observations,
            &[],
        )
        .await;
        drop(state);
        assert_eq!(
            bound,
            vec![HostApprovalDecision {
                request_id: "req-bridged".into(),
                approved: true,
                decided_by: HostApprovalAuthority::AgentPolicy,
                reason: Some("Delegated to Bcode host tool bridge".into()),
            }]
        );
    }
}
