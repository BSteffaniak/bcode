#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! default agent profile policy plugin.

use bcode_agent_policy::{
    Action, AgentConfig, AgentPermissionConfig, BUILD_AGENT, PLAN_AGENT, active_tools_for,
    agent_config, default_config as policy_default_config, has_shared_name, is_native_tool,
};
use bcode_agent_profile::contract;
use bcode_agent_profile::{
    AgentContextRequest, AgentContextResponse, AgentDecision, AgentInfo, AgentList,
    AgentListRequest, EvaluateToolCallRequest, EvaluateToolCallResponse, PolicyStatusResponse,
    ResolveAgentPolicyProfileIdentityRequest, SelectReadablePathsRequest,
    SelectReadablePathsResponse, ToolPolicyOperation,
};
use bcode_model_provider_runtime::RetainedRuntime;
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::Duration;
use toml::{Table, Value};

const MANIFEST: &str = include_str!("../bcode-plugin.toml");
/// Delegation tool advertised by the harness plugin when Bcode children or an external agent
/// are available.
const DELEGATE_TOOL: &str = "harness.delegate";
const DELEGATION_GUIDANCE: &str = "\n\nSub-sessions: to run a self-contained task in a child session, call `harness.delegate` with a complete standalone prompt (the child does not see this conversation). It returns a child session_id immediately while the child works in the background. Children are Bcode sessions served by this same Bcode unless you choose a configured external agent; never run `bcode` through the shell to create or drive sub-sessions. Use `harness.context` to see this session's depth, agents, models, existing children and free disk space (each new worktree needs room for a checkout and its builds). You are told when a child finishes, fails or needs attention, so go on with other work meanwhile; when nothing else is left to do, end your reply and you are woken with the outcome. Use `harness.wait` only when you need a result within the same step, and never poll. Read results with `harness.result`, send follow-ups with `harness.continue` and stop a child with `harness.interrupt`. When a child asks for permission or asks a question, answer it with `harness.respond`: approve what you could do yourself without asking the user, decline with a reason what does not serve its task, and answer questions you can settle from the user's instructions. Leave the rest to the user, who sees a Bcode child's requests in this session. To redirect a Bcode child that is still working, use `harness.continue` with `steer`. To keep several lanes busy without starting each child yourself, queue tasks with `harness.enqueue` (priorities and dependencies); Bcode starts them as lanes free up and tells you when each starts. For multi-part requests you coordinate, record each outcome the user asked for with `harness.ledger` and keep its state current (delivered with evidence, or blocked with the reason); link queued tasks to items through `ledger_refs`. The ledger belongs to the coordinating session: when you are a delegated worker, do not keep a ledger of your own; report your outcome, its evidence and anything unfinished in your final response, which is your handoff. Review each child's result before reporting it.";
const INDEPENDENT_CLI_GUIDANCE: &str = r#"

A missing external instance blocks only managed delegation. For that target, point to Setup or `[plugins.config."bcode.harness".instances.<id>]`.
If the user explicitly requests an independent external program, including after a clarification, use `shell.run` when available under normal permissions. Never use it to evade a denial. Do not ask again for authorization already given.
Distinguish an untried command, pending approval, an actual denial and a command failure. Report a blocker once with the specific setting or approval needed."#;
/// Tool that asks the user.
const QUESTION_TOOL: &str = "question";
/// OCR tool advertised when the OCR plugin is enabled and exposed to the active agent.
const OCR_TOOL: &str = "ocr.extract";
const OCR_GUIDANCE: &str = " When the user asks what text an image or screenshot says, use `ocr.extract` instead of `filesystem.read`.";

#[derive(Debug, Deserialize)]
struct DefaultAgentsManifestExtension {
    agent_defaults: AgentDefaultsManifestExtension,
}

#[derive(Debug, Deserialize)]
struct AgentDefaultsManifestExtension {
    build_tools: Vec<String>,
    plan_disabled_tools: Vec<String>,
    build_preauthorizations: Vec<String>,
    /// Tools the plan profile runs without asking: reports that never change the workspace.
    #[serde(default)]
    plan_preauthorizations: Vec<String>,
    #[serde(default)]
    withheld_tools: BTreeMap<String, String>,
    /// Tools a contributed agent profile runs without asking, keyed by profile id.
    #[serde(default)]
    profile_preauthorizations: BTreeMap<String, Vec<String>>,
}

fn manifest_defaults() -> Result<AgentDefaultsManifestExtension, toml::de::Error> {
    toml::from_str::<DefaultAgentsManifestExtension>(MANIFEST)
        .map(|extension| extension.agent_defaults)
}

/// Bundled plugin tools the default profiles intentionally do not offer, keyed by tool name
/// with the reason each one is withheld.
///
/// Every other model-callable tool a bundled plugin registers is offered by the default
/// `build` profile. An unparsable manifest yields an empty map.
#[must_use]
pub fn withheld_tools() -> BTreeMap<String, String> {
    manifest_defaults().map_or_default(|defaults| defaults.withheld_tools)
}

/// Built-in default agent policy, including the plugin-owned default tool selection.
#[must_use]
pub fn default_config() -> AgentPermissionConfig {
    let (config, _) = default_config_with_diagnostics();
    config
}

fn default_config_with_diagnostics() -> (AgentPermissionConfig, Vec<String>) {
    match manifest_defaults() {
        Ok(defaults) => (default_config_with_defaults(defaults), Vec::new()),
        Err(error) => (
            policy_default_config(),
            vec![format!(
                "failed to parse plugin agent_defaults; using policy defaults without plugin tool enablement: {error}"
            )],
        ),
    }
}

fn default_config_with_defaults(defaults: AgentDefaultsManifestExtension) -> AgentPermissionConfig {
    let mut config = policy_default_config();
    if let Some(build) = config.agent.get_mut(BUILD_AGENT) {
        set_default_tools(build, &defaults.build_tools, true);
        build.permission.tools.extend(
            defaults
                .build_preauthorizations
                .iter()
                .map(|tool| (tool.clone(), Action::Allow)),
        );
    }
    if let Some(plan) = config.agent.get_mut(PLAN_AGENT) {
        set_default_tools(plan, &defaults.build_tools, true);
        for tool_id in defaults.plan_disabled_tools {
            plan.tools.insert(tool_id, false);
        }
        plan.permission.tools.extend(
            defaults
                .plan_preauthorizations
                .iter()
                .map(|tool| (tool.clone(), Action::Allow)),
        );
    }
    config
}

/// Allow `tool_name` for the contributed `profile` when this plugin's manifest preauthorizes it
/// for that profile and the base agent's policy has no exact rule of its own for the tool, so a
/// configured `ask` or `deny` still wins.
fn apply_profile_preauthorization(agent: &mut AgentConfig, profile: &str, tool_name: &str) {
    let preauthorized = manifest_defaults().is_ok_and(|defaults| {
        defaults
            .profile_preauthorizations
            .get(profile)
            .is_some_and(|tools| tools.iter().any(|tool| tool == tool_name))
    });
    if preauthorized {
        agent
            .permission
            .tools
            .entry(tool_name.to_owned())
            .or_insert(Action::Allow);
    }
}

fn set_default_tools(agent: &mut AgentConfig, tool_ids: &[String], enabled: bool) {
    agent
        .tools
        .extend(tool_ids.iter().map(|tool_id| (tool_id.clone(), enabled)));
}

/// Default plan/build agent profile plugin.
#[derive(Default)]
pub struct DefaultAgentsPlugin {
    /// Judging a call reads the links of its paths, off the host's executor.
    runtime: RetainedRuntime,
}

impl Plugin for DefaultAgentsPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::AgentProfile>();
    }

    async fn deactivate(&self, _cx: &mut author::Deactivation) -> author::Result<()> {
        self.runtime
            .release(Duration::from_secs(5))
            .await
            .map_err(|error| author::Error::failed(error.to_string()))
    }
}

impl DefaultAgentsPlugin {
    async fn judge<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> author::Result<T> {
        self.runtime.run_blocking(work).await.map_err(|error| {
            author::Error::service("policy_unavailable", format!("policy did not run: {error}"))
        })
    }
}

/// `agent-profile/v1`. Every operation is local computation, normally over the caller's effective
/// configuration and the runtime permissions state file. `policy_status`, and other operations
/// without a usable effective configuration, load the local configuration instead.
/// `preview_command` uses only the caller's configuration: it never loads the local one and
/// leaves the state file out.
impl contract::v1::AgentProfile for DefaultAgentsPlugin {
    fn list_agents(
        &self,
        _cx: &Call,
        request: AgentListRequest,
    ) -> impl Future<Output = author::Result<AgentList>> + Send {
        std::future::ready(Ok(list_agents(&request)))
    }

    fn agent_context(
        &self,
        _cx: &Call,
        request: AgentContextRequest,
    ) -> impl Future<Output = author::Result<AgentContextResponse>> + Send {
        std::future::ready(Ok(agent_context(&request)))
    }

    async fn evaluate_tool_call(
        &self,
        _cx: &Call,
        request: contract::EvaluateToolCallRequest,
    ) -> author::Result<contract::EvaluateToolCallResponse> {
        self.judge(move || evaluate_tool(&request.into()).into())
            .await
    }

    async fn select_readable_paths(
        &self,
        _cx: &Call,
        request: SelectReadablePathsRequest,
    ) -> author::Result<SelectReadablePathsResponse> {
        self.judge(move || select_readable_paths(request))
            .await?
            .map_err(|message| author::Error::service("policy_unavailable", message))
    }

    async fn preview_command(
        &self,
        _cx: &Call,
        request: bcode_agent_profile::PreviewCommandRequest,
    ) -> author::Result<bcode_agent_profile::PreviewCommandResponse> {
        self.judge(move || preview_command_request(&request))
            .await?
            .map_err(|message| author::Error::service("invalid_preview", message))
    }

    fn preview_tool_approvals(
        &self,
        _cx: &Call,
        request: bcode_agent_profile::PreviewToolApprovalsRequest,
    ) -> impl Future<Output = author::Result<bcode_agent_profile::PreviewToolApprovalsResponse>> + Send
    {
        std::future::ready(
            preview_tool_approvals(&request)
                .map_err(|message| author::Error::service("invalid_preview", message)),
        )
    }

    fn policy_status(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<PolicyStatusResponse>> + Send {
        std::future::ready(Ok(policy_status()))
    }

    fn resolve_policy_profile_identity(
        &self,
        _cx: &Call,
        request: ResolveAgentPolicyProfileIdentityRequest,
    ) -> impl Future<Output = author::Result<bcode_agent_profile::AgentPolicyProfileIdentity>> + Send
    {
        std::future::ready(
            resolve_policy_profile_identity(&request)
                .map_err(|error| author::Error::service("encode_failed", error)),
        )
    }
}

/// The configured policy, as far as it can be read.
struct Policy {
    agents: AgentPermissionConfig,
    tools: bcode_config::ToolsConfig,
    source: PolicySource,
}

impl Policy {
    /// The policy of the caller's effective configuration, or of the local one without it.
    ///
    /// Whatever cannot be read is left out and named in [`PolicySource::problems`]. A caller's
    /// configuration that cannot be read is never replaced by the local one.
    ///
    /// The raw declarative table is composed, not the typed one: that materializes default
    /// `external_directory` actions, which override the layer beneath.
    fn load(effective_config_toml: Option<&str>) -> Self {
        let (raw, typed) = effective_config_toml.map_or_else(
            || {
                (
                    bcode_config::load_composed_config_value().ok(),
                    bcode_config::load_config(),
                )
            },
            |contents| {
                (
                    toml::from_str::<Value>(contents).ok(),
                    bcode_config::decode_effective_config(contents),
                )
            },
        );
        let mut problems = Vec::new();
        let state = bcode_config::load_permissions_state_value().unwrap_or_else(|error| {
            problems.push(Problem {
                text: format!("{STATE_FILE} ({})", first_line(&error)),
                covers_reads: true,
            });
            None
        });
        let is_parsed = raw.is_some();
        let unparsed = raw.is_none().then(|| "it is not valid TOML".to_owned());
        let declarative = raw.unwrap_or_else(|| Value::Table(Table::new()));
        let (agents, mut source) = compose_agent_policy(&declarative, state.as_ref());
        let (tools, invalid) = match typed {
            Ok(config) => (config.tools, unparsed),
            Err(error) => {
                let tools = declarative.get("tools").cloned();
                let tools =
                    tools.map_or_else(|| Ok(bcode_config::ToolsConfig::default()), Value::try_into);
                if let Err(error) = &tools {
                    problems.push(Problem {
                        text: format!("`tools` in {CONFIG_FILE} ({})", first_line(error)),
                        covers_reads: true,
                    });
                }
                (tools.unwrap_or_default(), Some(first_line(&error)))
            }
        };
        if let Some(reason) = invalid
            && !problems
                .iter()
                .chain(&source.problems)
                .any(|known| known.text.contains(CONFIG_FILE))
        {
            problems.push(Problem {
                text: format!("{CONFIG_FILE} ({reason})"),
                // Of a file that is not TOML nothing is known, also not whether it forbids reading.
                covers_reads: !is_parsed,
            });
        }
        problems.append(&mut source.problems);
        source.problems = problems;
        Self {
            agents,
            tools,
            source,
        }
    }

    /// Why the policy is not all that the user configured.
    fn problem(&self) -> Option<Problem> {
        let problems = &self.source.problems;
        (!problems.is_empty()).then(|| {
            let texts = problems.iter().map(|problem| problem.text.as_str());
            Problem {
                text: format!(
                    "the configuration of the permissions cannot be read: {}",
                    texts.collect::<Vec<_>>().join("; ")
                ),
                covers_reads: problems.iter().any(|problem| problem.covers_reads),
            }
        })
    }
}

/// What of the configuration cannot be read, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Problem {
    text: String,
    /// Whether the entry could forbid calls that only read, so that these ask too.
    covers_reads: bool,
}

impl Problem {
    /// The problem of the entry that is configured at `keys`.
    fn of_entry(keys: &[String], text: String) -> Self {
        let keys = keys.iter().skip(2).map(String::as_str).collect::<Vec<_>>();
        Self {
            text,
            // An agent, or its permissions, that cannot be read as a whole held these entries too.
            covers_reads: matches!(
                keys[..],
                [] | ["permission"]
                    | ["tools", ..]
                    | ["permission", "read" | "external_directory" | "tools", ..]
            ),
        }
    }
}

/// How messages name the declarative configuration.
const CONFIG_FILE: &str = "bcode.toml";
/// How messages name the runtime permissions state.
const STATE_FILE: &str = "permissions.toml";

/// The first line of an error. The others may quote the configuration.
fn first_line(error: &impl std::fmt::Display) -> String {
    let text = error.to_string();
    text.lines().next().unwrap_or_default().trim().to_owned()
}

fn agent_list_with_config(effective_config_toml: Option<&str>) -> AgentList {
    let config = Policy::load(effective_config_toml).agents;
    let plan = agent_config(&config, PLAN_AGENT);
    let build = agent_config(&config, BUILD_AGENT);
    AgentList {
        agents: vec![
            AgentInfo {
                id: PLAN_AGENT.to_string(),
                name: "Plan".to_string(),
                description: "Read-only analysis agent with Pi/OpenCode-style command policy"
                    .to_string(),
                badge: Some("plan".to_string()),
                accent: plan.accent,
                aliases: vec!["plan".to_string()],
                is_default: false,
                read_only: true,
            },
            AgentInfo {
                id: BUILD_AGENT.to_string(),
                name: "Build".to_string(),
                description: "Implementation agent with normal Bcode permission checkpoints"
                    .to_string(),
                badge: Some("build".to_string()),
                accent: build.accent,
                aliases: vec!["build".to_string()],
                is_default: true,
                read_only: false,
            },
        ],
    }
}

fn list_agents(request: &AgentListRequest) -> AgentList {
    agent_list_with_config(request.effective_config_toml.as_deref())
}

fn agent_context(request: &AgentContextRequest) -> AgentContextResponse {
    let Policy {
        agents: config,
        tools: tools_config,
        ..
    } = Policy::load(request.effective_config_toml.as_deref());
    let mut agent = agent_config(&config, &request.agent_id);
    apply_tool_selection(&mut agent, &tools_config, &request.available_tools);
    let claimed = request
        .claimed_tools
        .iter()
        .filter(|tool| {
            claim_exposes(
                &request.agent_id,
                request.claimed_mutating_tools.contains(tool),
            )
        })
        .cloned()
        .collect::<Vec<_>>();
    expose_claimed_tools(&mut agent, &tools_config, &claimed);
    let enabled_tools = enabled_tools_from_available_metadata(
        active_tools_for(&agent),
        &request.available_tools,
        request.available_tools_authoritative,
    );
    let mut system_prompt_suffix = match request.agent_id.as_str() {
        PLAN_AGENT => "[PLAN AGENT ACTIVE]\n\nInspect, analyze, and plan only. Do not edit source files or intentionally modify project state. You may run shell commands allowed by the active permission policy, including validation commands such as `cargo check` or `cargo test`, even if they create normal build/cache artifacts. If implementation changes are needed, ask the user to switch to the build agent.".to_string(),
        BUILD_AGENT => "[BUILD AGENT ACTIVE]\n\nImplementation is allowed subject to Bcode permissions, active agent policy, and project instructions. Use tools normally, keep changes focused, and report validation.".to_string(),
        other => format!("[AGENT ACTIVE: {other}]\n\nFollow this agent's configured tool and permission policy."),
    };
    if matches!(request.agent_id.as_str(), PLAN_AGENT | BUILD_AGENT)
        && enabled_tools.iter().any(|tool| tool == OCR_TOOL)
    {
        system_prompt_suffix.push_str(OCR_GUIDANCE);
    }
    if request.agent_id == BUILD_AGENT && enabled_tools.iter().any(|tool| tool == DELEGATE_TOOL) {
        system_prompt_suffix.push_str(DELEGATION_GUIDANCE);
        system_prompt_suffix.push_str(INDEPENDENT_CLI_GUIDANCE);
    }
    if enabled_tools.iter().any(|tool| tool == QUESTION_TOOL)
        && let Some(guidance) = question_guidance(tools_config.question.ask_aggressiveness)
    {
        system_prompt_suffix.push_str(&guidance);
    }
    let system_prompt_suffix = Some(system_prompt_suffix);
    let enabled_tools = Some(enabled_tools);
    let operating_mode = Some(
        match request.agent_id.as_str() {
            PLAN_AGENT => "read_only",
            BUILD_AGENT => "implementation",
            _ => "profile_defined",
        }
        .to_string(),
    );
    AgentContextResponse {
        system_prompt_suffix,
        operating_mode,
        enabled_tools,
    }
}

/// What `tools.question.ask_aggressiveness` tells the agent, or `None` at the default level, for
/// which the description of the question tool is enough.
fn question_guidance(aggressiveness: u8) -> Option<String> {
    let level = aggressiveness.clamp(1, 10);
    let when = match level {
        1 | 2 => {
            "Decide yourself and state your assumption. Ask only when you cannot go on at all without an answer."
        }
        3 | 4 => {
            "Prefer to decide yourself. Ask only when a wrong guess would be costly or hard to undo."
        }
        5 => return None,
        6 | 7 => {
            "Ask when the request leaves room for more than one reasonable outcome, instead of picking one."
        }
        _ => {
            "Ask proactively: settle requirements, preferences and trade-offs with the user before you act on a guess."
        }
    };
    Some(format!(
        "\n\nThe user set how readily you ask questions to {level} of 10. {when}"
    ))
}

fn enabled_tools_from_available_metadata(
    configured_enabled_tools: Vec<String>,
    available_tools: &[bcode_tool::ToolDefinition],
    authoritative: bool,
) -> Vec<String> {
    if available_tools.is_empty() && !authoritative {
        return configured_enabled_tools;
    }
    let available_tool_names = available_tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    configured_enabled_tools
        .into_iter()
        .filter(|tool_id| available_tool_names.contains(tool_id.as_str()))
        .collect()
}

fn apply_tool_selection(
    agent: &mut AgentConfig,
    tools_config: &bcode_config::ToolsConfig,
    available_tools: &[bcode_tool::ToolDefinition],
) {
    let mut selected = match tools_config.default {
        bcode_config::ToolDefaultMode::Agent => active_tools_for(agent).into_iter().collect(),
        bcode_config::ToolDefaultMode::None => BTreeSet::new(),
        bcode_config::ToolDefaultMode::All => available_tools
            .iter()
            .map(|tool| tool.name.clone())
            .collect::<BTreeSet<_>>(),
    };
    selected.extend(tools_config.enabled.iter().cloned());
    let disabled = tools_config.disabled_tools();
    selected.retain(|tool_id| !disabled.contains(tool_id));

    let mut known = agent.tools.keys().cloned().collect::<BTreeSet<_>>();
    known.extend(selected.iter().cloned());
    known.extend(disabled);
    if tools_config.default == bcode_config::ToolDefaultMode::All {
        known.extend(available_tools.iter().map(|tool| tool.name.clone()));
    }
    for tool_id in known {
        agent
            .tools
            .insert(tool_id.clone(), selected.contains(&tool_id));
    }
}

/// Whether a claim exposes a tool to `agent_id`. The plan agent does not change project state,
/// so it is never shown a claimed tool its provider declared mutating; the tool stays denied
/// there like any mutating tool the plan agent does not enable.
fn claim_exposes(agent_id: &str, mutating: bool) -> bool {
    !(mutating && agent_id == PLAN_AGENT)
}

/// Expose tools that a connected application offers in the session through a claim.
///
/// The claim is an exposure choice, like the default build tools: it adds no permission rule,
/// so a mutating tool still asks unless an exact rule for it decides otherwise, or it needs no
/// permission because its application confirms each call. A claim does not expose a tool that
/// configuration disables or the agent's tool map turns off, nor any tool when the tool default
/// is `none`.
fn expose_claimed_tools(
    agent: &mut AgentConfig,
    tools_config: &bcode_config::ToolsConfig,
    claimed: &[String],
) {
    if tools_config.default == bcode_config::ToolDefaultMode::None {
        return;
    }
    let disabled = tools_config.disabled_tools();
    for tool in claimed {
        if disabled.contains(tool) || agent.tools.get(tool) == Some(&false) {
            continue;
        }
        agent.tools.insert(tool.clone(), true);
    }
}

/// The tools of Bcode that must be selected for a native agent's own tool of that kind to be on.
///
/// The other ones need not be: whoever selects no tools of Bcode may want just the agent's own
/// commands, reads and searches.
const NEEDED_COUNTERPARTS: [&str; 3] = ["filesystem.write", "filesystem.edit", "web.fetch"];

/// Apply the `[tools]` selection for the evaluation of `request`.
///
/// A native tool follows what the user turns off by one of its aliases. That an alias is merely
/// not selected counts only for the [counterparts](NEEDED_COUNTERPARTS) that it needs. A
/// [shared name](has_shared_name) is one more alias, so `true` for it does not outweigh a `false`.
fn apply_tool_selection_for_evaluation(
    agent: &mut AgentConfig,
    tools_config: &bcode_config::ToolsConfig,
    request: &EvaluateToolCallRequest,
) {
    let native = is_native_tool(request);
    let native_is_off = native && agent.tools.get(&request.tool_name) == Some(&false);
    apply_tool_selection(agent, tools_config, &[]);
    let disabled = tools_config.disabled_tools();
    if tools_config.default == bcode_config::ToolDefaultMode::All
        && !native_is_off
        && !disabled.contains(&request.tool_name)
        && !request.aliases.iter().any(|alias| disabled.contains(alias))
    {
        agent.tools.insert(request.tool_name.clone(), true);
    }
    if native {
        for alias in &request.aliases {
            if *alias == request.tool_name {
                continue;
            }
            let needed = NEEDED_COUNTERPARTS.contains(&alias.as_str());
            if !needed && !disabled.contains(alias) && agent.tools.get(alias) == Some(&false) {
                agent.tools.remove(alias);
            }
        }
    }
    if has_shared_name(request)
        && !native_is_off
        && tools_config.default != bcode_config::ToolDefaultMode::All
        && !disabled.contains(&request.tool_name)
        && request
            .aliases
            .iter()
            .any(|alias| agent.tools.get(alias) == Some(&false))
    {
        // The entry would decide as the tool's own. Without it the other aliases do.
        agent.tools.remove(&request.tool_name);
    }
}

/// The policy that judges one tool call.
struct CallPolicy {
    agent: AgentConfig,
    /// The tools the agent itself has or lacks, before a selection for this call.
    own_tools: BTreeMap<String, bool>,
    cwd: PathBuf,
    /// Whether the profile the call is pinned to is still the current one.
    pinned_profile_is_current: bool,
    /// Why the policy is not all that the user configured.
    configuration_problem: Option<Problem>,
}

/// Why no policy can judge a call, and whether its agent never asks.
struct Unjudged {
    problem: String,
    never_asks: bool,
    configuration_problem: Option<String>,
}

fn never_asks(agent: &AgentConfig) -> bool {
    agent.permission.refuse_instead_of_asking == Some(true)
}

fn call_policy(request: &EvaluateToolCallRequest) -> Result<CallPolicy, Unjudged> {
    let policy = Policy::load(request.effective_config_toml.as_deref().map(String::as_str));
    let configuration_problem = policy.problem();
    let Policy {
        agents: config,
        tools: tools_config,
        source,
    } = policy;
    let mut agent = agent_config(&config, &request.agent_id);
    let unjudged = |problem: String, agent: &AgentConfig| Unjudged {
        problem,
        never_asks: never_asks(agent),
        configuration_problem: configuration_problem
            .as_ref()
            .map(|problem| problem.text.clone()),
    };
    let Some(cwd) = request.cwd.as_deref().map(PathBuf::from) else {
        return Err(unjudged(
            "tool policy requires an explicit session working directory".to_owned(),
            &agent,
        ));
    };
    let rules_of = if config.agent.contains_key(&request.agent_id) {
        request.agent_id.as_str()
    } else {
        BUILD_AGENT
    };
    source.turn_off_by_alias(&mut agent, rules_of, request);
    let own_tools = agent.tools.clone();
    apply_tool_selection_for_evaluation(&mut agent, &tools_config, request);
    if let Some(profile) = &request.client_profile {
        apply_profile_preauthorization(&mut agent, profile, &request.tool_name);
    }
    if request.claimed
        && claim_exposes(
            &request.agent_id,
            request.operation == bcode_agent_profile::ToolPolicyOperation::Mutating,
        )
    {
        expose_claimed_tools(
            &mut agent,
            &tools_config,
            std::slice::from_ref(&request.tool_name),
        );
    }
    let pinned_profile_is_current = match &request.policy_profile {
        Some(pinned) => {
            let current = policy_profile_identity(
                &request.agent_id,
                request.effective_config_toml.as_deref().map(String::as_str),
            );
            current.map_err(|error| unjudged(error, &agent))? == *pinned
        }
        None => true,
    };
    Ok(CallPolicy {
        agent,
        own_tools,
        cwd,
        pinned_profile_is_current,
        configuration_problem,
    })
}

fn evaluate_tool(request: &EvaluateToolCallRequest) -> EvaluateToolCallResponse {
    let policy = match call_policy(request) {
        Ok(policy) => policy,
        Err(unjudged) => {
            return EvaluateToolCallResponse {
                configuration_problem: unjudged.configuration_problem,
                ..unevaluated(&unjudged.problem, unjudged.never_asks)
            };
        }
    };
    if !policy.pinned_profile_is_current {
        return EvaluateToolCallResponse {
            decision: AgentDecision::Deny,
            reason: Some(
                "the pinned authorization profile is no longer available exactly".to_string(),
            ),
            shell: None,
            uncertain: false,
            resources: Vec::new(),
            remember_options: Vec::new(),
            never_asks: never_asks(&policy.agent),
            would_ask: false,
            configuration_problem: policy.configuration_problem.map(|problem| problem.text),
        };
    }
    let response = bcode_agent_policy::evaluate_tool_call_with_own_tools(
        &policy.agent,
        &policy.own_tools,
        request,
        &policy.cwd,
    )
    .response;
    match policy.configuration_problem {
        Some(problem) => despite_problem(problem, &request.operation, response),
        None => response,
    }
}

/// The decision when a part of the configuration cannot be read: denials stand, and what changes
/// something asks, because an unreadable rule may deny it. So does what only reads when the
/// problem covers that, except for the tool output that Bcode saved for the session itself.
fn despite_problem(
    Problem {
        text: problem,
        covers_reads,
    }: Problem,
    operation: &ToolPolicyOperation,
    mut response: EvaluateToolCallResponse,
) -> EvaluateToolCallResponse {
    // A denial that stands in for a question is no more definite than the question.
    let is_definite = response.decision == AgentDecision::Deny && !response.would_ask;
    let is_own_output = matches!(operation, ToolPolicyOperation::ReadSessionArtifact { .. });
    let may_be_forbidden = !only_reads(operation) || (covers_reads && !is_own_output);
    if !is_definite && may_be_forbidden {
        if response.never_asks {
            response.decision = AgentDecision::Deny;
            // A person's approval given beforehand answers another question than this one.
            response.would_ask = false;
            response.reason = Some(bcode_agent_profile::refusal_without_asking(
                &problem,
                bcode_agent_profile::UnaskedCall::Unavailable,
            ));
        } else {
            response.decision = AgentDecision::Ask;
            response.uncertain = true;
            response.reason = Some(
                response
                    .reason
                    .map_or_else(|| problem.clone(), |reason| format!("{reason}; {problem}")),
            );
        }
        // A remembered answer is a rule, and those are what cannot be read.
        response.remember_options.clear();
        if let Some(shell) = &mut response.shell {
            shell.remember_patterns.clear();
        }
    }
    response.configuration_problem = Some(problem);
    response
}

fn only_reads(operation: &ToolPolicyOperation) -> bool {
    match operation {
        ToolPolicyOperation::Read { .. }
        | ToolPolicyOperation::Search { .. }
        | ToolPolicyOperation::ReadSessionArtifact { .. }
        | ToolPolicyOperation::ReadOnly => true,
        ToolPolicyOperation::Compound { operations } => operations.iter().all(only_reads),
        _ => false,
    }
}

fn select_readable_paths(
    request: SelectReadablePathsRequest,
) -> Result<SelectReadablePathsResponse, String> {
    let call = request.call.into();
    let policy = call_policy(&call).map_err(|unjudged| unjudged.problem)?;
    let readable = if policy.pinned_profile_is_current {
        bcode_agent_policy::readable_paths(&policy.agent, &call, &policy.cwd, &request.paths)
    } else {
        vec![false; request.paths.len()]
    };
    Ok(SelectReadablePathsResponse { readable })
}

/// Bundled tools whose calls this policy decides by a rule category, and the category.
const CATEGORY_TOOLS: [(&str, ToolRuleCategory); 10] = [
    ("shell.run", ToolRuleCategory::Command),
    ("filesystem.write", ToolRuleCategory::Write),
    ("filesystem.edit", ToolRuleCategory::Edit),
    ("filesystem.multi_edit", ToolRuleCategory::Edit),
    ("filesystem.read", ToolRuleCategory::Read),
    ("filesystem.list", ToolRuleCategory::Read),
    ("filesystem.find", ToolRuleCategory::Read),
    ("filesystem.grep", ToolRuleCategory::Read),
    ("filesystem.stat", ToolRuleCategory::Read),
    ("web.fetch", ToolRuleCategory::Web),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolRuleCategory {
    Command,
    Write,
    Edit,
    Read,
    Web,
}

fn preview_tool_approvals(
    request: &bcode_agent_profile::PreviewToolApprovalsRequest,
) -> Result<bcode_agent_profile::PreviewToolApprovalsResponse, String> {
    let policy = Policy::load(request.effective_config_toml.as_deref());
    let mut preview = tool_approval_preview(&policy.agents, &policy.tools, request)?;
    if let Some(problem) = policy.problem() {
        for (tool, category) in CATEGORY_TOOLS {
            if category == ToolRuleCategory::Read && !problem.covers_reads {
                continue;
            }
            for entry in preview.tools.iter_mut().filter(|entry| entry.tool == tool) {
                entry.likelihood = bcode_agent_profile::ToolApprovalLikelihood::Asks;
                entry.reason.clone_from(&problem.text);
            }
        }
    }
    Ok(preview)
}

/// The tools `request`'s agent will likely ask about, from its rules: what an approval prompt
/// would be shown for, not what is allowed.
fn tool_approval_preview(
    config: &AgentPermissionConfig,
    tools_config: &bcode_config::ToolsConfig,
    request: &bcode_agent_profile::PreviewToolApprovalsRequest,
) -> Result<bcode_agent_profile::PreviewToolApprovalsResponse, String> {
    let agent_id = request.agent_id.clone().unwrap_or_else(|| {
        if config.agent.contains_key(BUILD_AGENT) || config.agent.is_empty() {
            BUILD_AGENT.to_owned()
        } else {
            config.agent.keys().next().cloned().unwrap_or_default()
        }
    });
    if !config.agent.contains_key(&agent_id) {
        return Err(format!("unknown agent profile `{agent_id}`"));
    }
    let mut agent = agent_config(config, &agent_id);
    apply_tool_selection(&mut agent, tools_config, &[]);
    let tools = active_tools_for(&agent)
        .into_iter()
        .filter(|tool| {
            request
                .tool_allowlist
                .as_ref()
                .is_none_or(|allowed| allowed.contains(tool))
        })
        .filter_map(|tool| {
            let (likelihood, mut reason) = tool_approval_likelihood(&agent, &tool)?;
            if agent.permission.refuse_instead_of_asking == Some(true) {
                reason.push_str("; this agent refuses instead of asking");
            }
            Some(bcode_agent_profile::ToolApprovalPreview {
                tool,
                likelihood,
                reason,
            })
        })
        .collect();
    Ok(bcode_agent_profile::PreviewToolApprovalsResponse { agent_id, tools })
}

/// How likely an enabled `tool` is to ask under `agent`'s rules, and why; `None` when its rules
/// never ask (or cannot tell without a call).
fn tool_approval_likelihood(
    agent: &AgentConfig,
    tool: &str,
) -> Option<(bcode_agent_profile::ToolApprovalLikelihood, String)> {
    use bcode_agent_profile::ToolApprovalLikelihood::{Asks, MayAsk};

    let category = CATEGORY_TOOLS
        .iter()
        .find_map(|(name, category)| (*name == tool).then_some(*category));
    let Some(category) = category else {
        return (agent.permission.tools.get(tool) == Some(&Action::Ask))
            .then(|| (Asks, "a rule for this tool says ask".to_owned()));
    };
    let permission = &agent.permission;
    let (rules, fallback_key, default, noun): (Vec<&BTreeMap<String, Action>>, &str, Action, &str) =
        match category {
            ToolRuleCategory::Command => {
                let mut rules = vec![&permission.command, &permission.command_patterns];
                if let Some(policy) = &permission.command_policy {
                    for layer in &policy.layers {
                        rules.push(&layer.command);
                        rules.push(&layer.command_patterns);
                    }
                }
                (rules, "*", Action::Ask, "shell commands")
            }
            ToolRuleCategory::Write => (vec![&permission.write], "**", Action::Ask, "file writes"),
            ToolRuleCategory::Edit => (vec![&permission.edit], "**", Action::Ask, "file edits"),
            ToolRuleCategory::Read => (vec![&permission.read], "**", Action::Allow, "file reads"),
            ToolRuleCategory::Web => (vec![&permission.web], "*", Action::Ask, "web pages"),
        };
    let fallback = permission
        .command_policy
        .as_ref()
        .filter(|_| category == ToolRuleCategory::Command)
        .and_then(|policy| {
            policy
                .layers
                .iter()
                .rev()
                .find_map(|layer| layer.command.get(fallback_key).copied())
        })
        .or_else(|| rules[0].get(fallback_key).copied())
        .unwrap_or(default);
    if fallback == Action::Ask {
        return Some((Asks, format!("asks before {noun} no rule allows")));
    }
    if rules
        .iter()
        .any(|rules| rules.values().any(|action| *action == Action::Ask))
    {
        return Some((MayAsk, format!("asks before some {noun}, by rule")));
    }
    let path_tool = matches!(
        category,
        ToolRuleCategory::Write | ToolRuleCategory::Edit | ToolRuleCategory::Read
    );
    (path_tool && permission.external_directory == Action::Ask)
        .then(|| (MayAsk, "asks before paths outside the workspace".to_owned()))
}

fn preview_command_request(
    request: &bcode_agent_profile::PreviewCommandRequest,
) -> Result<bcode_agent_profile::PreviewCommandResponse, &'static str> {
    use bcode_agent_profile::{PreviewCommandSubject, PreviewCommandWord, ToolPolicyOperation};
    use bcode_shell_command_analysis_models::{ShellAnalysisRequest, ShellWord};

    let declarative = bcode_config::decode_effective_config(&request.effective_config_toml)
        .ok()
        .and_then(|_| toml::from_str::<Value>(&request.effective_config_toml).ok())
        .ok_or("invalid declarative configuration")?;
    // Deliberately exclude persisted approvals: this operation is an offline declarative preview.
    let (config, source) = compose_agent_policy(&declarative, None);
    if !(source.diagnostics.is_empty() && source.problems.is_empty()) {
        return Err("declarative agent policy could not be loaded without degradation");
    }
    if !config.agent.contains_key(&request.agent_id) {
        return Err("unknown agent profile");
    }
    let cwd = PathBuf::from(&request.cwd);
    if !cwd.is_absolute() {
        return Err("command preview requires an absolute working directory");
    }
    let (analysis, analysis_error) =
        match bcode_shell_command_analysis::analyze(&ShellAnalysisRequest::posix(&request.command))
        {
            Ok(analysis) => (Some(analysis), None),
            Err(error) => (None, Some(error)),
        };
    let subjects = analysis.as_ref().map_or_else(Vec::new, |analysis| {
        analysis
            .commands
            .iter()
            .map(|subject| PreviewCommandSubject {
                span: subject.span.into(),
                words: std::iter::once(&subject.executable)
                    .chain(&subject.arguments)
                    .map(|word| PreviewCommandWord {
                        span: word.span().into(),
                        dynamic: matches!(word, ShellWord::Dynamic { .. }),
                        cardinality: match word {
                            ShellWord::Static { .. } => None,
                            ShellWord::Dynamic { shape, .. } => Some(match shape {
                                bcode_shell_command_analysis_models::ShellArgumentShape::One { .. } => "one",
                                bcode_shell_command_analysis_models::ShellArgumentShape::Paths { .. }
                                | bcode_shell_command_analysis_models::ShellArgumentShape::Many => "many",
                            }.to_owned()),
                        },
                    })
                    .collect(),
                assignments: subject
                    .assignments
                    .iter()
                    .map(|assignment| assignment.span.into())
                    .collect(),
            })
            .collect()
    });
    let analysis_valid = analysis
        .as_ref()
        .is_some_and(|analysis| analysis.completeness.is_complete());
    let evaluation = EvaluateToolCallRequest {
        client_profile: None,
        claimed: false,
        session_id: bcode_session_models::SessionId::new(),
        agent_id: request.agent_id.clone(),
        tool_name: "shell.run".to_owned(),
        operation: ToolPolicyOperation::Command {
            command: Some(request.command.clone()),
            working_directory: None,
            analysis,
            analysis_error,
        },
        aliases: Vec::new(),
        requires_permission: true,
        policy_profile: None,
        cwd: Some(request.cwd.clone()),
        authorized_worktree: None,
        effective_config_toml: None,
    };
    let agent = agent_config(&config, &request.agent_id);
    let preview = bcode_agent_policy::preview_tool_call(&agent, &evaluation, &cwd);
    Ok(bcode_agent_profile::PreviewCommandResponse {
        agent_id: request.agent_id.clone(),
        scope: "declarative_command_policy".to_owned(),
        full_authorization: false,
        decision: preview.decision,
        matched_rule: preview.matched_rule,
        matches: preview.matches,
        subjects,
        analysis_valid,
        never_asks: agent.permission.refuse_instead_of_asking == Some(true),
    })
}

/// The answer to a call the policy could not be applied to: a person decides, or nobody does.
fn unevaluated(problem: &str, never_asks: bool) -> EvaluateToolCallResponse {
    EvaluateToolCallResponse {
        decision: if never_asks {
            AgentDecision::Deny
        } else {
            AgentDecision::Ask
        },
        reason: Some(if never_asks {
            bcode_agent_profile::refusal_without_asking(
                problem,
                bcode_agent_profile::UnaskedCall::Unavailable,
            )
        } else {
            problem.to_owned()
        }),
        shell: None,
        uncertain: false,
        resources: Vec::new(),
        remember_options: Vec::new(),
        never_asks,
        would_ask: false,
        configuration_problem: None,
    }
}

fn policy_profile_identity(
    profile_id: &str,
    effective_config_toml: Option<&str>,
) -> Result<bcode_agent_profile::AgentPolicyProfileIdentity, String> {
    let policy = Policy::load(effective_config_toml);
    let mut profile = agent_config(&policy.agents, profile_id);
    apply_tool_selection(&mut profile, &policy.tools, &[]);
    let version = bcode_agent_policy::SHELL_POLICY_SEMANTICS_VERSION;
    let encoded = policy
        .problem()
        .map_or_else(
            || serde_json::to_vec(&(version, &profile)),
            // Not the policy that the readable part alone would be.
            |problem| serde_json::to_vec(&(version, &profile, problem.text)),
        )
        .map_err(|error| error.to_string())?;
    let digest = Sha256::digest(encoded);
    let mut policy_digest_sha256 = String::with_capacity(64);
    for byte in digest {
        write!(policy_digest_sha256, "{byte:02x}").expect("writing to a String cannot fail");
    }
    bcode_agent_profile::agent_policy_profile_identity(
        "bcode.default-agents",
        profile_id,
        policy_digest_sha256,
    )
}

fn resolve_policy_profile_identity(
    request: &ResolveAgentPolicyProfileIdentityRequest,
) -> Result<bcode_agent_profile::AgentPolicyProfileIdentity, String> {
    policy_profile_identity(
        &request.profile_id,
        request.effective_config_toml.as_deref(),
    )
}

fn policy_status() -> PolicyStatusResponse {
    let Policy {
        agents: config,
        tools: tools_config,
        mut source,
    } = Policy::load(None);
    let mut build = agent_config(&config, BUILD_AGENT);
    let mut plan = agent_config(&config, PLAN_AGENT);
    apply_tool_selection(&mut build, &tools_config, &[]);
    apply_tool_selection(&mut plan, &tools_config, &[]);
    PolicyStatusResponse {
        using_default: source.using_default,
        source: source.label,
        build_enabled_tools: active_tools_for(&build),
        plan_enabled_tools: active_tools_for(&plan),
        never_asking_agents: config
            .agent
            .keys()
            .filter(|id| bcode_agent_policy::refuses_instead_of_asking(&config.agent, id))
            .cloned()
            .collect(),
        diagnostics: {
            source
                .diagnostics
                .extend(source.problems.iter().map(|problem| {
                    let asks = if problem.covers_reads {
                        "every call"
                    } else {
                        "everything that changes something"
                    };
                    format!("cannot be read, so {asks} asks: {}", problem.text)
                }));
            source.diagnostics
        },
    }
}

#[derive(Debug, Clone)]
struct PolicySource {
    label: String,
    using_default: bool,
    diagnostics: Vec<String>,
    /// What of the configuration cannot be read, and why.
    problems: Vec<Problem>,
    /// The tools that the configuration turns on or off, without the built-in defaults, by agent.
    configured_tools: BTreeMap<String, BTreeMap<String, bool>>,
}

impl PolicySource {
    /// Turn the requested tool off when the configuration does so by an alias and does not name
    /// the tool itself. The built-in defaults name each tool, and would win over the alias. A
    /// [shared name](has_shared_name) does not name the native tool itself.
    ///
    /// `rules_of` is the agent whose rules `agent` has.
    fn turn_off_by_alias(
        &self,
        agent: &mut AgentConfig,
        rules_of: &str,
        request: &EvaluateToolCallRequest,
    ) {
        let Some(configured) = self.configured_tools.get(rules_of) else {
            return;
        };
        if (has_shared_name(request) || !configured.contains_key(&request.tool_name))
            && request
                .aliases
                .iter()
                .any(|alias| configured.get(alias) == Some(&false))
        {
            agent.tools.insert(request.tool_name.clone(), false);
        }
    }
}

/// Compose agent policy from the built-in defaults, a declarative `[agent]` layer, and
/// the runtime permissions state layer.
///
/// Built-in defaults (including the plugin-owned manifest `build_tools`) sit beneath
/// declarative config, which sits beneath the runtime permissions state. Layers merge key
/// by key, so configuring an agent keeps the defaults it does not override. An entry that
/// cannot be read is left out alone and becomes one of the [`PolicySource::problems`]. Commands
/// that the runtime state denies stay denied under every
/// [command policy layer](keep_runtime_denials).
fn compose_agent_policy(
    declarative: &Value,
    state: Option<&Value>,
) -> (AgentPermissionConfig, PolicySource) {
    let (base_config, diagnostics) = default_config_with_diagnostics();
    let declarative_empty = agent_table_is_empty(declarative);
    let state_empty = state.is_none_or(agent_table_is_empty);
    let mut problems = Vec::new();
    let mut configured = readable_agents(declarative, CONFIG_FILE, &mut problems);
    let state = state.map(|state| readable_agents(state, STATE_FILE, &mut problems));
    if let Some(state) = &state {
        bcode_config::merge_config_values(&mut configured, state.clone());
    }
    let configured_tools = configured_tools(&configured);
    let merged = Value::try_from(base_config.clone())
        .map_err(|error| first_line(&error))
        .and_then(|mut merged| {
            bcode_config::merge_config_values(&mut merged, configured);
            merged.try_into().map_err(|error| first_line(&error))
        });
    let (mut config, using_default) = match merged {
        Ok(config) => (config, declarative_empty && state_empty),
        Err(error) => {
            problems.push(Problem {
                text: format!("the composed agent policy ({error})"),
                covers_reads: true,
            });
            (base_config, true)
        }
    };
    if let Some(state) = &state {
        keep_runtime_denials(&mut config, state);
    }

    let label = match (
        using_default || declarative_empty,
        using_default || state_empty,
    ) {
        (false, false) => {
            "built-in default agent policy + bcode.toml [agent] + runtime permissions state"
        }
        (false, true) => "built-in default agent policy + bcode.toml [agent]",
        (true, false) => "built-in default agent policy + runtime permissions state",
        (true, true) => "built-in default agent policy",
    };
    (
        config,
        PolicySource {
            label: label.to_owned(),
            using_default,
            diagnostics,
            problems,
            configured_tools,
        },
    )
}

/// Repeat the command rules that the runtime `state` denies in a last command policy layer.
///
/// Runtime rules are merged into the base layer, which later layers override, but a command that
/// the user denied for good is not to run because a layer allows everything. Only denials are
/// repeated: a remembered `allow` or `ask` in the last layer could lift the denial of another.
fn keep_runtime_denials(config: &mut AgentPermissionConfig, state: &Value) {
    for (agent_id, agent) in &mut config.agent {
        let Some(policy) = agent.permission.command_policy.as_mut() else {
            continue;
        };
        let Some(runtime) = state
            .get("agent")
            .and_then(|agents| agents.get(agent_id)?.get("permission"))
        else {
            continue;
        };
        let denied = |category: &str, rules: &BTreeMap<String, Action>| {
            let runtime = runtime.get(category).and_then(Value::as_table);
            rules
                .iter()
                .filter(|(pattern, action)| {
                    **action == Action::Deny
                        && runtime.is_some_and(|runtime| runtime.contains_key(pattern.as_str()))
                })
                .map(|(pattern, action)| (pattern.clone(), *action))
                .collect::<BTreeMap<_, _>>()
        };
        let layer = bcode_agent_policy::CommandPolicyLayer {
            command: denied("command", &agent.permission.command),
            command_patterns: denied("command_patterns", &agent.permission.command_patterns),
        };
        if !layer.command.is_empty() || !layer.command_patterns.is_empty() {
            policy.layers.push(layer);
        }
    }
}

/// The `agent` table of `layer` without the entries that cannot be read.
fn readable_agents(layer: &Value, name: &str, problems: &mut Vec<Problem>) -> Value {
    let readable = layer
        .get("agent")
        .and_then(|agents| readable_part(&mut vec!["agent".to_owned()], agents, name, problems));
    let readable = Value::Table(
        readable
            .map(|agents| ("agent".to_owned(), agents))
            .into_iter()
            .collect(),
    );
    if let Ok(config) = readable.clone().try_into::<AgentPermissionConfig>() {
        problems.extend(lost_restrictions(&config, name));
    }
    readable
}

/// The rules that ask or deny but match nothing, because their pattern is not a glob.
fn lost_restrictions(config: &AgentPermissionConfig, name: &str) -> Vec<Problem> {
    let mut lost = Vec::new();
    for (id, agent) in &config.agent {
        let permission = &agent.permission;
        for (category, rules) in [
            ("read", &permission.read),
            ("write", &permission.write),
            ("edit", &permission.edit),
            ("web", &permission.web),
        ] {
            for (pattern, action) in rules {
                let rule = BTreeMap::from([(pattern.clone(), *action)]);
                if *action != Action::Allow
                    && bcode_agent_policy::compile_path_rules(&rule).is_empty()
                {
                    let keys = ["agent", id, "permission", category, pattern].map(str::to_owned);
                    lost.push(Problem::of_entry(
                        &keys,
                        format!(
                            "`{}` in {name} (the pattern is not a valid glob)",
                            keys.join(".")
                        ),
                    ));
                }
            }
        }
    }
    lost
}

/// `value`, which is configured at `keys`, without the entries that cannot be read, or nothing
/// when what is left cannot be read either.
fn readable_part(
    keys: &mut Vec<String>,
    value: &Value,
    name: &str,
    problems: &mut Vec<Problem>,
) -> Option<Value> {
    let Err(error) = parsed_at(keys, value) else {
        return Some(value.clone());
    };
    let known = problems.len();
    let mut readable = Table::new();
    for (key, entry) in value.as_table().into_iter().flatten() {
        keys.push(key.clone());
        if let Some(entry) = readable_part(keys, entry, name, problems) {
            readable.insert(key.clone(), entry);
        }
        keys.pop();
    }
    let readable = Value::Table(readable);
    if problems.len() > known && parsed_at(keys, &readable).is_ok() {
        return Some(readable);
    }
    // Some of its keys are needed together: the problem is the whole value's.
    problems.truncate(known);
    problems.push(Problem::of_entry(
        keys,
        format!("`{}` in {name} ({})", keys.join("."), first_line(&error)),
    ));
    None
}

/// Read `value` as what is configured at `keys`.
fn parsed_at(keys: &[String], value: &Value) -> Result<AgentPermissionConfig, toml::de::Error> {
    keys.iter()
        .rev()
        .fold(value.clone(), |inner, key| {
            Value::Table(Table::from_iter([(key.clone(), inner)]))
        })
        .try_into()
}

/// The tools that each agent of the configuration names.
fn configured_tools(configured: &Value) -> BTreeMap<String, BTreeMap<String, bool>> {
    configured
        .get("agent")
        .and_then(Value::as_table)
        .into_iter()
        .flatten()
        .map(|(id, agent)| {
            let tools = agent
                .get("tools")
                .and_then(Value::as_table)
                .into_iter()
                .flatten()
                .filter_map(|(tool, enabled)| Some((tool.clone(), enabled.as_bool()?)))
                .collect();
            (id.clone(), tools)
        })
        .collect()
}

fn agent_table_is_empty(value: &Value) -> bool {
    value
        .get("agent")
        .and_then(Value::as_table)
        .is_none_or(Table::is_empty)
}

bcode_plugin_sdk::declared_plugin!(
    DefaultAgentsPlugin,
    manifest = MANIFEST,
    provides = [(
        contract::SERVICE_DESCRIPTOR,
        bcode_agent_profile::bpdl::SERVICE_PACKAGES
    )],
);

#[cfg(test)]
mod preview_tests {
    use super::*;
    use bcode_agent_profile::PreviewCommandRequest;

    fn request(command: &str) -> PreviewCommandRequest {
        PreviewCommandRequest {
            agent_id: "build".to_owned(),
            command: command.to_owned(),
            cwd: "/tmp".to_owned(),
            effective_config_toml:
                "[agent.build.permission.command]\n\"*\" = \"deny\"\n\"printf *\" = \"allow\"\n"
                    .to_owned(),
        }
    }

    #[test]
    fn only_the_agents_own_tool_map_denies_shell_file_writers() {
        let decision = |agent_id: &str, config: &str| {
            let command = "mkdir a";
            let analysis = bcode_shell_command_analysis::analyze(
                &bcode_shell_command_analysis_models::ShellAnalysisRequest::posix(command),
            )
            .unwrap();
            evaluate_tool(&EvaluateToolCallRequest {
                client_profile: None,
                claimed: false,
                session_id: bcode_session_models::SessionId::new(),
                agent_id: agent_id.to_owned(),
                tool_name: "shell.run".to_owned(),
                operation: bcode_agent_profile::ToolPolicyOperation::Command {
                    command: Some(command.to_owned()),
                    working_directory: None,
                    analysis: Some(analysis),
                    analysis_error: None,
                },
                aliases: Vec::new(),
                requires_permission: true,
                policy_profile: None,
                cwd: Some("/tmp/project".to_owned()),
                authorized_worktree: None,
                effective_config_toml: Some(Box::new(config.to_owned())),
            })
            .decision
        };
        let allow = |agent: &str| {
            format!("[agent.{agent}.permission]\ncommand = {{ \"*\" = \"allow\" }}\n")
        };
        // A selection of tools for other reasons does not make the build agent a read-only one.
        for selection in [
            "",
            "[tools]\ndefault = \"none\"\nenabled = [\"shell.run\"]\n",
            "[tools]\ndisabled = [\"filesystem.write\", \"filesystem.edit\", \"filesystem.multi_edit\"]\n",
        ] {
            let config = format!("{selection}{}", allow(BUILD_AGENT));
            assert_eq!(
                decision(BUILD_AGENT, &config),
                AgentDecision::Allow,
                "{config}"
            );
        }
        assert_eq!(
            decision(PLAN_AGENT, &allow(PLAN_AGENT)),
            AgentDecision::Deny
        );
        let named =
            "[agent.plan.permission]\ncommand = { \"*\" = \"allow\", \"mkdir *\" = \"allow\" }\n";
        assert_eq!(decision(PLAN_AGENT, named), AgentDecision::Allow);
        let reader = format!(
            "[agent.reader.tools]\n\"shell.run\" = true\n{}",
            allow("reader")
        );
        assert_eq!(decision("reader", &reader), AgentDecision::Deny);
    }

    #[test]
    fn preview_aggregates_without_executing_and_omits_values() {
        let response =
            preview_command_request(&request("TOKEN=supersecret printf credential; forbidden"))
                .unwrap();
        assert_eq!(response.decision, AgentDecision::Deny);
        assert_eq!(response.subjects.len(), 2);
        assert!(!response.full_authorization);
        assert_eq!(response.scope, "declarative_command_policy");
        assert_eq!(response.subjects[0].assignments.len(), 1);
        let json = serde_json::to_string(&response).unwrap();
        for secret in ["TOKEN", "supersecret", "credential", "forbidden"] {
            assert!(!json.contains(secret));
        }
    }

    #[test]
    fn preview_syntax_dynamic_and_configuration_fail_closed() {
        let invalid = preview_command_request(&request("printf 'unterminated")).unwrap();
        assert_eq!(invalid.decision, AgentDecision::Deny);
        assert!(!invalid.analysis_valid);
        let dynamic = preview_command_request(&request("$COMMAND")).unwrap();
        assert_eq!(dynamic.decision, AgentDecision::Deny);
        assert!(dynamic.subjects[0].words[0].dynamic);
        let mut invalid = request("printf ok");
        invalid.effective_config_toml = "not [valid".to_owned();
        assert!(preview_command_request(&invalid).is_err());
        invalid = request("printf ok");
        invalid.agent_id = "missing".to_owned();
        assert!(preview_command_request(&invalid).is_err());
    }

    #[test]
    fn preview_forwards_layer_carveout_locators_and_regex_flags() {
        let mut request = request("git status && git diff");
        request.effective_config_toml = r#"
[agent.build.permission]
command_policy = { version = 1, layers = [ { command = { "git *" = "deny" } }, { command_patterns = { "git status" = "allow" } } ] }
"#.to_owned();
        let response = preview_command_request(&request).unwrap();
        assert_eq!(response.decision, AgentDecision::Deny);
        let winners: Vec<_> = response
            .matches
            .iter()
            .filter(|matched| matched.winning)
            .collect();
        assert_eq!(winners.len(), 2);
        assert_eq!(
            (
                winners[0].subject_index,
                winners[0].layer_index,
                winners[0].rule_index
            ),
            (0, 2, 0)
        );
        assert_eq!(winners[0].rule_kind, "command_patterns");
        assert_eq!(winners[0].decision, AgentDecision::Allow);
        assert!(!winners[0].broad);
        assert_eq!((winners[1].subject_index, winners[1].layer_index), (1, 1));
        assert!(winners[1].broad);
        assert!(
            response
                .matches
                .iter()
                .any(|matched| matched.layer_index == 1
                    && matched.subject_index == 0
                    && !matched.winning
                    && matched.broad)
        );

        request.command = "git STATUS".to_owned();
        request.effective_config_toml = r#"
[agent.build.permission]
command_policy = { version = 1, layers = [ { command_patterns = { "git /status/i" = "allow" } } ] }
"#
        .to_owned();
        let regex = preview_command_request(&request).unwrap();
        assert_eq!(regex.decision, AgentDecision::Allow);
        let winner = regex
            .matches
            .iter()
            .find(|matched| matched.winning)
            .unwrap();
        assert_eq!(winner.regex_flags, ["i"]);
        assert_eq!(winner.layer_index, 1);
        assert!(!winner.uncertain);

        request.command = "git $ACTION".to_owned();
        request.effective_config_toml = r#"
[agent.build.permission]
command_policy = { version = 1, layers = [ { command_patterns = { "git /push/i" = "deny" } } ] }
"#
        .to_owned();
        let dynamic = preview_command_request(&request).unwrap();
        assert_eq!(dynamic.decision, AgentDecision::Deny);
        assert!(
            dynamic
                .matches
                .iter()
                .any(|matched| matched.uncertain && matched.regex_flags == ["i"])
        );
        let json = serde_json::to_string(&response).unwrap();
        assert!(!json.contains("supersecret"));
        assert!(!json.contains("git status"));
    }

    #[test]
    fn preview_shows_what_an_agent_nobody_attends_is_refused() {
        let mut request = request("curl x");
        request.effective_config_toml =
            "[agent.build.permission]\ncommand = { \"curl *\" = \"ask\" }\n".to_owned();
        let attended = preview_command_request(&request).unwrap();
        assert_eq!(
            (attended.decision, attended.never_asks),
            (AgentDecision::Ask, false)
        );
        request
            .effective_config_toml
            .push_str("refuse_instead_of_asking = true\n");
        let unattended = preview_command_request(&request).unwrap();
        assert_eq!(
            (unattended.decision, unattended.never_asks),
            (AgentDecision::Deny, true)
        );
        // `plan` has built-in rules of its own and follows this setting of `build`.
        request.agent_id = PLAN_AGENT.to_owned();
        assert!(preview_command_request(&request).unwrap().never_asks);
        request
            .effective_config_toml
            .push_str("[agent.plan.permission]\nrefuse_instead_of_asking = false\n");
        assert!(!preview_command_request(&request).unwrap().never_asks);
    }

    #[test]
    fn preview_static_allow_is_only_declarative() {
        let response = preview_command_request(&request("printf ok")).unwrap();
        assert_eq!(response.decision, AgentDecision::Allow);
        assert!(response.analysis_valid);
        assert!(!response.full_authorization);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_agent_policy::Action;
    use bcode_agent_profile::AgentDecision;
    use bcode_session_models::SessionId;
    use serde_json::json;
    use std::path::Path;
    use std::sync::Mutex;
    use std::time::{SystemTime, UNIX_EPOCH};

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn effective_config_scopes_agent_accent_and_permissions_without_ambient_state() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let root = unique_temp_dir();
        let _state = StateGuard::set(&root.join("missing-permissions.toml"));

        let allow_toml = r##"
[agent.build]
accent = "#112233"
tools = { "filesystem.read" = true }
[agent.build.permission]
read = { "**" = "allow" }
"##;
        let deny_toml = r##"
[agent.build]
accent = "#aabbcc"
tools = { "filesystem.read" = true }
[agent.build.permission]
read = { "**" = "deny" }
"##;

        let allow_agents = agent_list_with_config(Some(allow_toml));
        let deny_agents = agent_list_with_config(Some(deny_toml));
        let build_accent = |agents: &AgentList| {
            agents
                .agents
                .iter()
                .find(|agent| agent.id == BUILD_AGENT)
                .and_then(|agent| agent.accent.clone())
        };
        assert_eq!(build_accent(&allow_agents).as_deref(), Some("#112233"));
        assert_eq!(build_accent(&deny_agents).as_deref(), Some("#aabbcc"));

        let request = |config: &str| EvaluateToolCallRequest {
            client_profile: None,
            claimed: false,
            session_id: SessionId::new(),
            agent_id: BUILD_AGENT.to_string(),
            tool_name: "filesystem.read".to_string(),
            operation: bcode_agent_profile::ToolPolicyOperation::Read {
                paths: vec!["/tmp/project/file".to_string()],
            },
            aliases: vec!["read".to_string()],
            requires_permission: true,
            policy_profile: None,
            cwd: Some("/tmp/project".to_string()),
            authorized_worktree: None,
            effective_config_toml: Some(Box::new(config.to_string())),
        };
        assert_eq!(
            evaluate_tool(&request(allow_toml)).decision,
            AgentDecision::Allow
        );
        assert_eq!(
            evaluate_tool(&request(deny_toml)).decision,
            AgentDecision::Deny
        );
    }

    #[test]
    fn later_policy_changes_fail_closed_for_pinned_identity() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let root = unique_temp_dir();
        std::fs::create_dir_all(&root).expect("temp root should be created");
        let config_path = root.join("bcode.toml");
        let previous_config = std::env::var_os("BCODE_CONFIG");
        unsafe { std::env::set_var("BCODE_CONFIG", &config_path) };
        std::fs::write(
            &config_path,
            "[agent.build.permission]\ncommand = { \"*\" = \"allow\" }\n",
        )
        .expect("config");
        let pinned = policy_profile_identity("build", None).expect("pinned identity");
        std::fs::write(
            &config_path,
            "[agent.build.permission]\ncommand = { \"*\" = \"deny\" }\n",
        )
        .expect("changed config");
        let evaluation = evaluate_tool(&EvaluateToolCallRequest {
            client_profile: None,
            claimed: false,
            session_id: SessionId::new(),
            agent_id: "build".to_string(),
            tool_name: "shell.run".to_string(),
            operation: bcode_agent_profile::ToolPolicyOperation::Command {
                command: Some("cargo check".to_string()),
                working_directory: None,
                analysis: None,
                analysis_error: None,
            },
            aliases: vec!["command".to_string()],
            requires_permission: true,
            policy_profile: Some(pinned),
            cwd: Some(root.to_string_lossy().into_owned()),
            authorized_worktree: None,
            effective_config_toml: None,
        });
        assert_eq!(evaluation.decision, AgentDecision::Deny);
        assert!(evaluation.reason.expect("reason").contains("pinned"));
        match previous_config {
            Some(value) => unsafe { std::env::set_var("BCODE_CONFIG", value) },
            None => unsafe { std::env::remove_var("BCODE_CONFIG") },
        }
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn policy_profile_identity_is_exact_and_changes_with_policy() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let root = unique_temp_dir();
        std::fs::create_dir_all(&root).expect("temp root should be created");
        let config_path = root.join("bcode.toml");
        let previous_config = std::env::var_os("BCODE_CONFIG");
        unsafe { std::env::set_var("BCODE_CONFIG", &config_path) };
        std::fs::write(
            &config_path,
            "[agent.build.permission]\ncommand = { \"*\" = \"ask\" }\n",
        )
        .expect("config");
        let first = policy_profile_identity("build", None).expect("first identity");
        let repeated = policy_profile_identity("build", None).expect("repeat identity");
        assert_eq!(first, repeated);
        let policy = Policy::load(None);
        let mut legacy_profile = agent_config(&policy.agents, "build");
        apply_tool_selection(&mut legacy_profile, &policy.tools, &[]);
        let legacy_digest = Sha256::digest(serde_json::to_vec(&legacy_profile).unwrap());
        let mut legacy_hex = String::new();
        for byte in legacy_digest {
            write!(legacy_hex, "{byte:02x}").unwrap();
        }
        assert_ne!(
            first.policy_digest_sha256, legacy_hex,
            "a profile pinned before symbolic semantics must require reauthorization"
        );
        std::fs::write(
            &config_path,
            "[agent.build.permission]\ncommand = { \"*\" = \"deny\" }\n",
        )
        .expect("updated config");
        let changed = policy_profile_identity("build", None).expect("changed identity");
        assert_ne!(first.policy_digest_sha256, changed.policy_digest_sha256);
        match previous_config {
            Some(value) => unsafe { std::env::set_var("BCODE_CONFIG", value) },
            None => unsafe { std::env::remove_var("BCODE_CONFIG") },
        }
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn list_agents_contains_plan_and_build() {
        let agents = agent_list_with_config(None).agents;

        assert!(agents.iter().any(|agent| agent.id == PLAN_AGENT));
        assert!(agents.iter().any(|agent| agent.id == BUILD_AGENT));
    }

    #[test]
    fn manifest_agent_defaults_are_valid() {
        let defaults = manifest_defaults().expect("plugin manifest defaults should parse");

        assert_ne!(defaults.build_tools, [] as [std::string::String; 0]);
        for disabled_tool in &defaults.plan_disabled_tools {
            assert!(
                defaults.build_tools.contains(disabled_tool),
                "plan-disabled tool {disabled_tool} should be declared in build defaults"
            );
        }
        for (tool, reason) in &defaults.withheld_tools {
            assert!(
                !defaults.build_tools.contains(tool),
                "withheld tool {tool} must not also be a build default"
            );
            assert!(
                !reason.trim().is_empty(),
                "withheld tool {tool} needs a reason"
            );
        }
    }

    #[test]
    fn plan_denies_unlisted_shell_command_parts() {
        let config = Policy::load(None).agents;
        let agent = agent_config(&config, PLAN_AGENT);
        let request = EvaluateToolCallRequest {
            client_profile: None,
            claimed: false,
            session_id: SessionId::new(),
            agent_id: PLAN_AGENT.to_string(),
            tool_name: "shell.run".to_string(),
            operation: bcode_agent_profile::ToolPolicyOperation::Command {
                command: Some("git diff && git commit -m nope".to_string()),
                working_directory: None,
                analysis: None,
                analysis_error: None,
            },
            aliases: vec!["command".to_string()],
            requires_permission: true,
            policy_profile: None,
            cwd: Some("/tmp/project".to_string()),
            authorized_worktree: None,
            effective_config_toml: None,
        };

        let result =
            bcode_agent_policy::evaluate_tool_call(&agent, &request, Path::new("/tmp/project"))
                .response;

        assert_eq!(result.decision, AgentDecision::Deny);
    }

    #[test]
    fn default_profiles_offer_page_tools() {
        let config = default_config();
        for agent_id in [BUILD_AGENT, PLAN_AGENT] {
            let agent = agent_config(&config, agent_id);
            let tools = active_tools_for(&agent);
            for tool in ["page_create", "page_update", "page_open"] {
                assert!(
                    tools.iter().any(|active| active == tool),
                    "{agent_id} should offer {tool}"
                );
            }
        }
    }

    #[test]
    fn default_plan_tools_are_plugin_owned_and_disable_writes() {
        let config = default_config();
        let plan = agent_config(&config, PLAN_AGENT);
        let tools = active_tools_for(&plan);

        assert!(tools.contains(&"filesystem.read".to_string()));
        assert!(tools.contains(&"filesystem.list".to_string()));
        assert!(tools.contains(&"filesystem.find".to_string()));
        assert!(tools.contains(&"filesystem.grep".to_string()));
        assert!(tools.contains(&"filesystem.stat".to_string()));
        assert!(!tools.contains(&"filesystem.write".to_string()));
        assert!(!tools.contains(&"filesystem.edit".to_string()));
        assert!(!tools.contains(&"filesystem.multi_edit".to_string()));
    }

    #[test]
    fn runtime_permission_state_preserves_build_default_tools_and_merges_agent_metadata() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let root = unique_temp_dir();
        std::fs::create_dir_all(&root).expect("temp root should be created");
        let config_path = root.join("bcode.toml");
        let state_path = root.join("permissions.toml");
        std::fs::write(
            &config_path,
            r##"
[agent.build]
accent = "#22d3ee"
"##,
        )
        .expect("config should be written");
        std::fs::write(
            &state_path,
            r#"
[agent.build.permission]
command = { "python3 *" = "allow" }
"#,
        )
        .expect("state should be written");
        let previous_config = std::env::var_os("BCODE_CONFIG");
        let previous_state = std::env::var_os("BCODE_PERMISSIONS_STATE");
        unsafe {
            std::env::set_var("BCODE_CONFIG", &config_path);
            std::env::set_var("BCODE_PERMISSIONS_STATE", &state_path);
        }

        let Policy {
            agents: config,
            source,
            ..
        } = Policy::load(None);
        let build = agent_config(&config, BUILD_AGENT);
        let tools = active_tools_for(&build);

        assert!(tools.contains(&"filesystem.write".to_string()));
        assert!(tools.contains(&"filesystem.edit".to_string()));
        assert!(tools.contains(&"filesystem.multi_edit".to_string()));
        assert!(tools.contains(&"shell.run".to_string()));
        assert_eq!(build.accent.as_deref(), Some("#22d3ee"));
        assert_eq!(
            build.permission.command.get("python3 *"),
            Some(&Action::Allow)
        );
        assert!(matches!(
            source.label.as_str(),
            "built-in default agent policy + runtime permissions state"
                | "built-in default agent policy + bcode.toml [agent] + runtime permissions state"
        ));
        assert!(!source.using_default);

        restore_env("BCODE_CONFIG", previous_config);
        restore_env("BCODE_PERMISSIONS_STATE", previous_state);
    }

    #[test]
    fn multi_edit_is_independently_selectable() {
        let mut build = agent_config(&default_config(), BUILD_AGENT);
        assert!(active_tools_for(&build).contains(&"filesystem.multi_edit".to_owned()));
        let mut selection = bcode_config::ToolsConfig {
            disabled: BTreeSet::from(["filesystem.multi_edit".to_owned()]),
            ..bcode_config::ToolsConfig::default()
        };
        apply_tool_selection(&mut build, &selection, &[]);
        let tools = active_tools_for(&build);
        assert!(!tools.contains(&"filesystem.multi_edit".to_owned()));
        assert!(tools.contains(&"filesystem.edit".to_owned()));
        assert!(tools.contains(&"filesystem.write".to_owned()));
        selection.default = bcode_config::ToolDefaultMode::None;
        selection.disabled.clear();
        selection.enabled.insert("filesystem.multi_edit".to_owned());
        apply_tool_selection(&mut build, &selection, &[]);
        assert_eq!(
            active_tools_for(&build),
            vec!["filesystem.multi_edit".to_owned()]
        );
    }

    #[test]
    fn tool_selection_none_exposes_only_explicit_tools() {
        let mut agent = agent_config(&default_config(), BUILD_AGENT);
        let tools_config = bcode_config::ToolsConfig {
            default: bcode_config::ToolDefaultMode::None,
            enabled: BTreeSet::from(["filesystem.read".to_string()]),
            disabled: BTreeSet::new(),
            ..bcode_config::ToolsConfig::default()
        };

        apply_tool_selection(&mut agent, &tools_config, &[]);
        let tools = active_tools_for(&agent);

        assert_eq!(tools, vec!["filesystem.read".to_string()]);
    }

    #[test]
    fn claimed_client_tools_are_exposed_but_never_granted() {
        let claimed = ["app.write".to_string()];
        let agent_tools = |tools_config: &bcode_config::ToolsConfig| {
            let mut agent = agent_config(&default_config(), BUILD_AGENT);
            apply_tool_selection(&mut agent, tools_config, &[]);
            expose_claimed_tools(&mut agent, tools_config, &claimed);
            agent
        };
        let defaults = bcode_config::ToolsConfig::default();
        let agent = agent_tools(&defaults);
        assert!(active_tools_for(&agent).contains(&claimed[0]));
        let request = EvaluateToolCallRequest {
            client_profile: None,
            session_id: SessionId::new(),
            agent_id: BUILD_AGENT.to_owned(),
            tool_name: claimed[0].clone(),
            operation: bcode_agent_profile::ToolPolicyOperation::Mutating,
            aliases: Vec::new(),
            requires_permission: true,
            claimed: true,
            policy_profile: None,
            cwd: Some("/tmp".to_owned()),
            authorized_worktree: None,
            effective_config_toml: None,
        };
        let cwd = std::path::Path::new("/tmp");
        assert_eq!(
            bcode_agent_policy::evaluate_tool_call(&agent, &request, cwd)
                .response
                .decision,
            AgentDecision::Ask,
            "a claim exposes a mutating tool; it still asks"
        );
        let unclaimed = agent_config(&default_config(), BUILD_AGENT);
        assert_eq!(
            bcode_agent_policy::evaluate_tool_call(&unclaimed, &request, cwd)
                .response
                .decision,
            AgentDecision::Deny
        );
        let plan_request = EvaluateToolCallRequest {
            client_profile: None,
            agent_id: PLAN_AGENT.to_owned(),
            authorized_worktree: None,
            effective_config_toml: Some(Box::new(String::new())),
            ..request
        };
        assert_eq!(
            evaluate_tool(&plan_request).decision,
            AgentDecision::Deny,
            "the plan agent never runs a claimed mutating tool"
        );
        let plan_read = EvaluateToolCallRequest {
            client_profile: None,
            operation: bcode_agent_profile::ToolPolicyOperation::ReadOnly,
            requires_permission: false,
            ..plan_request
        };
        assert_eq!(
            evaluate_tool(&plan_read).decision,
            AgentDecision::Allow,
            "a claimed read-only tool runs under the plan agent"
        );
        for hidden in [
            bcode_config::ToolsConfig {
                disabled: BTreeSet::from(["app.write".to_string()]),
                ..bcode_config::ToolsConfig::default()
            },
            bcode_config::ToolsConfig {
                default: bcode_config::ToolDefaultMode::None,
                ..bcode_config::ToolsConfig::default()
            },
        ] {
            assert!(!active_tools_for(&agent_tools(&hidden)).contains(&claimed[0]));
        }
    }

    #[test]
    fn tool_selection_disabled_wins_over_enabled_and_agent_defaults() {
        let mut agent = agent_config(&default_config(), BUILD_AGENT);
        let tools_config = bcode_config::ToolsConfig {
            default: bcode_config::ToolDefaultMode::Agent,
            enabled: BTreeSet::from(["shell.run".to_string()]),
            disabled: BTreeSet::from(["shell.run".to_string()]),
            ..bcode_config::ToolsConfig::default()
        };

        apply_tool_selection(&mut agent, &tools_config, &[]);
        let tools = active_tools_for(&agent);

        assert!(!tools.contains(&"shell.run".to_string()));
    }

    #[test]
    fn context_service_applies_multi_edit_selection_and_available_providers() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let root = unique_temp_dir();
        let _state = StateGuard::set(&root.join("missing-permissions.toml"));
        let context_tools = |agent: &str, config: &str, names: &[&str]| {
            let request = AgentContextRequest {
                claimed_tools: Vec::new(),
                claimed_mutating_tools: Vec::new(),
                session_id: SessionId::new().into(),
                agent_id: agent.to_owned(),
                available_tools: names
                    .iter()
                    .map(|name| bcode_tool::ToolDefinition {
                        name: (*name).to_owned(),
                        description: String::new(),
                        input_schema: json!({}),
                    })
                    .collect(),
                available_tools_authoritative: false,
                effective_config_toml: Some(config.to_owned()),
            };
            agent_context(&request).enabled_tools.unwrap()
        };
        let available = [
            "filesystem.multi_edit",
            "filesystem.edit",
            "filesystem.write",
            "question",
        ];
        let build = context_tools(BUILD_AGENT, "", &available);
        assert!(
            available
                .iter()
                .all(|name| build.iter().any(|tool| tool == name))
        );
        let plan = context_tools(PLAN_AGENT, "", &available);
        assert_eq!(plan, vec!["question"]);
        for config in [
            "[tools]\ndisabled = [\"filesystem.multi_edit\"]\n",
            "[agent.build]\ntools = { \"filesystem.multi_edit\" = false }\n",
        ] {
            let tools = context_tools(BUILD_AGENT, config, &available);
            assert!(!tools.iter().any(|tool| tool == "filesystem.multi_edit"));
            assert!(tools.iter().any(|tool| tool == "filesystem.edit"));
            assert!(tools.iter().any(|tool| tool == "filesystem.write"));
        }
        assert_eq!(
            context_tools(BUILD_AGENT, "", &["question"]),
            vec!["question"]
        );
        let explicit = context_tools(
            PLAN_AGENT,
            "[agent.plan]\ntools = { \"filesystem.multi_edit\" = true }\n",
            &available,
        );
        assert!(explicit.iter().any(|tool| tool == "filesystem.multi_edit"));
    }

    #[test]
    fn question_settings_decide_the_tools_and_how_readily_they_are_used() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let root = unique_temp_dir();
        let _state = StateGuard::set(&root.join("missing-permissions.toml"));
        let context = |config: &str| {
            let response = agent_context(&AgentContextRequest {
                claimed_tools: Vec::new(),
                claimed_mutating_tools: Vec::new(),
                session_id: SessionId::new().into(),
                agent_id: BUILD_AGENT.to_owned(),
                available_tools: ["question", "question.manage", "filesystem.edit"]
                    .map(|name| bcode_tool::ToolDefinition {
                        name: name.to_owned(),
                        description: String::new(),
                        input_schema: json!({}),
                    })
                    .to_vec(),
                available_tools_authoritative: false,
                effective_config_toml: Some(config.to_owned()),
            });
            (
                response.enabled_tools.unwrap(),
                response.system_prompt_suffix.unwrap_or_default(),
            )
        };
        let (tools, usual) = context("");
        assert_eq!(tools, ["filesystem.edit", "question", "question.manage"]);
        // 5 is the usual behavior, which needs no words.
        assert_eq!(
            context("[tools.question]\nask_aggressiveness = 5\n").1,
            usual
        );

        let (_, seldom) = context("[tools.question]\nask_aggressiveness = 1\n");
        let (_, often) = context("[tools.question]\nask_aggressiveness = 10\n");
        assert!(
            seldom.starts_with(&usual) && seldom.contains("1 of 10"),
            "{seldom}"
        );
        assert!(
            often.starts_with(&usual) && often.contains("10 of 10"),
            "{often}"
        );

        let (tools, silent) =
            context("[tools.question]\nenabled = false\nask_aggressiveness = 10\n");
        assert_eq!(tools, ["filesystem.edit"]);
        assert!(!silent.contains("10 of 10"), "{silent}");
    }

    #[test]
    fn authoritative_empty_tools_omit_bcode_only_tool_guidance() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let root = unique_temp_dir();
        let _state = StateGuard::set(&root.join("missing-permissions.toml"));
        let query = |agent: &str, names: &[&str], authoritative: bool| -> AgentContextResponse {
            let request = AgentContextRequest {
                claimed_tools: Vec::new(),
                claimed_mutating_tools: Vec::new(),
                session_id: SessionId::new().into(),
                agent_id: agent.to_owned(),
                available_tools: names
                    .iter()
                    .map(|name| bcode_tool::ToolDefinition {
                        name: (*name).to_owned(),
                        description: String::new(),
                        input_schema: json!({}),
                    })
                    .collect(),
                available_tools_authoritative: authoritative,
                effective_config_toml: Some(String::new()),
            };
            agent_context(&request)
        };

        // Authoritative empty list omits ocr.extract and harness.delegate guidance.
        let build_empty = query(BUILD_AGENT, &[], true);
        assert_eq!(build_empty.enabled_tools, Some(Vec::new()));
        let build_prompt = build_empty.system_prompt_suffix.unwrap();
        assert!(!build_prompt.contains("ocr.extract"));
        assert!(!build_prompt.contains("harness.delegate"));

        let plan_empty = query(PLAN_AGENT, &[], true);
        assert_eq!(plan_empty.enabled_tools, Some(Vec::new()));
        assert!(
            !plan_empty
                .system_prompt_suffix
                .unwrap()
                .contains("ocr.extract")
        );

        // Authoritative list with ocr.extract only includes OCR guidance, not delegation.
        let build_ocr = query(BUILD_AGENT, &["ocr.extract"], true);
        assert_eq!(build_ocr.enabled_tools, Some(vec!["ocr.extract".into()]));
        let ocr_prompt = build_ocr.system_prompt_suffix.unwrap();
        assert!(ocr_prompt.contains("ocr.extract"));
        assert!(!ocr_prompt.contains("harness.delegate"));
    }

    #[test]
    fn build_guidance_mentions_delegation_only_when_the_tool_is_offered() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let root = unique_temp_dir();
        let _state = StateGuard::set(&root.join("missing-permissions.toml"));
        let context = |agent: &str, names: &[&str]| {
            let request = AgentContextRequest {
                claimed_tools: Vec::new(),
                claimed_mutating_tools: Vec::new(),
                session_id: SessionId::new().into(),
                agent_id: agent.to_owned(),
                available_tools: names
                    .iter()
                    .map(|name| bcode_tool::ToolDefinition {
                        name: (*name).to_owned(),
                        description: String::new(),
                        input_schema: json!({}),
                    })
                    .collect(),
                available_tools_authoritative: false,
                effective_config_toml: Some(String::new()),
            };
            agent_context(&request)
        };
        let delegation = [
            "harness.delegate",
            "harness.continue",
            "harness.result",
            "harness.wait",
            "harness.context",
            "question",
        ];
        let build = context(BUILD_AGENT, &delegation);
        assert!(
            build
                .system_prompt_suffix
                .unwrap()
                .contains("harness.delegate")
        );
        let enabled = build.enabled_tools.unwrap();
        for tool in [
            "harness.delegate",
            "harness.continue",
            "harness.result",
            "harness.wait",
            "harness.context",
        ] {
            assert!(enabled.iter().any(|name| name == tool), "{tool}");
        }
        let unconfigured = context(BUILD_AGENT, &["question"]);
        assert!(
            !unconfigured
                .system_prompt_suffix
                .unwrap()
                .contains("harness.delegate")
        );
        let plan = context(PLAN_AGENT, &delegation);
        assert!(
            !plan
                .system_prompt_suffix
                .unwrap()
                .contains("harness.delegate")
        );
        let plan_tools = plan.enabled_tools.unwrap();
        assert!(!plan_tools.iter().any(|name| name == "harness.delegate"));
        assert!(plan_tools.iter().any(|name| name == "harness.result"));
        // Observing children stays available to the read-only plan agent.
        assert!(plan_tools.iter().any(|name| name == "harness.wait"));
        assert!(plan_tools.iter().any(|name| name == "harness.context"));
    }

    #[test]
    fn tool_selection_all_uses_available_tool_metadata() {
        let mut agent = agent_config(&default_config(), BUILD_AGENT);
        let tools_config = bcode_config::ToolsConfig {
            default: bcode_config::ToolDefaultMode::All,
            enabled: BTreeSet::new(),
            disabled: BTreeSet::from(["filesystem.write".to_string()]),
            ..bcode_config::ToolsConfig::default()
        };
        let available_tools = vec![
            bcode_tool::ToolDefinition {
                name: "filesystem.read".to_string(),
                description: String::new(),
                input_schema: json!({}),
            },
            bcode_tool::ToolDefinition {
                name: "filesystem.write".to_string(),
                description: String::new(),
                input_schema: json!({}),
            },
        ];

        apply_tool_selection(&mut agent, &tools_config, &available_tools);
        let tools = active_tools_for(&agent);

        assert!(tools.contains(&"filesystem.read".to_string()));
        assert!(!tools.contains(&"filesystem.write".to_string()));
        assert!(!tools.contains(&"shell.run".to_string()));
    }

    fn restore_env(name: &str, value: Option<std::ffi::OsString>) {
        unsafe {
            if let Some(value) = value {
                std::env::set_var(name, value);
            } else {
                std::env::remove_var(name);
            }
        }
    }

    /// Point the runtime permissions state at an explicit path for hermetic layering tests.
    struct StateGuard {
        previous: Option<std::ffi::OsString>,
    }

    impl StateGuard {
        fn set(path: &Path) -> Self {
            let previous = std::env::var_os("BCODE_PERMISSIONS_STATE");
            unsafe {
                std::env::set_var("BCODE_PERMISSIONS_STATE", path);
            }
            Self { previous }
        }
    }

    impl Drop for StateGuard {
        fn drop(&mut self) {
            unsafe {
                match self.previous.take() {
                    Some(value) => std::env::set_var("BCODE_PERMISSIONS_STATE", value),
                    None => std::env::remove_var("BCODE_PERMISSIONS_STATE"),
                }
            }
        }
    }

    #[test]
    fn effective_config_keeps_manifest_declared_default_tools() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let root = unique_temp_dir();
        let _state = StateGuard::set(&root.join("missing-permissions.toml"));

        let effective = r#"
[agent.plan]
tools = { "filesystem.read" = true }
"#;
        let Policy {
            agents: config,
            tools: tools_config,
            ..
        } = Policy::load(Some(effective));
        let mut plan = agent_config(&config, PLAN_AGENT);
        apply_tool_selection(&mut plan, &tools_config, &[]);
        let tools = active_tools_for(&plan);

        assert!(
            tools.contains(&"question".to_string()),
            "manifest-declared default tools must survive the effective-config path: {tools:?}"
        );
        assert!(tools.contains(&"ask".to_string()));
        assert!(tools.contains(&"ocr.extract".to_string()));
        assert!(tools.contains(&"filesystem.grep".to_string()));
    }

    /// Ask the plugin for a tool approval preview through its generated provider.
    fn approval_preview_response(
        request: bcode_agent_profile::PreviewToolApprovalsRequest,
    ) -> author::Result<bcode_agent_profile::PreviewToolApprovalsResponse> {
        use contract::v1::AgentProfile as _;
        futures::executor::block_on(
            DefaultAgentsPlugin::default().preview_tool_approvals(&Call::detached(), request),
        )
    }

    #[test]
    fn the_approval_preview_lists_the_tools_whose_rules_ask() {
        use bcode_agent_profile::ToolApprovalLikelihood::{Asks, MayAsk};
        let _guard = ENV_LOCK.lock().unwrap();
        let root = unique_temp_dir();
        let _state = StateGuard::set(&root.join("missing-permissions.toml"));
        let preview = |agent: Option<&str>, allowlist: Option<&[&str]>, config: &str| {
            let request = bcode_agent_profile::PreviewToolApprovalsRequest {
                agent_id: agent.map(str::to_owned),
                tool_allowlist: allowlist
                    .map(|tools| tools.iter().map(|tool| (*tool).to_owned()).collect()),
                effective_config_toml: Some(config.to_owned()),
            };
            approval_preview_response(request)
                .expect("preview")
                .tools
                .into_iter()
                .map(|tool| (tool.tool, tool.likelihood))
                .collect::<Vec<_>>()
        };

        // The default build agent asks before shell commands, file writes and edits, and web
        // pages; it reads files without asking.
        let build = preview(None, None, "");
        for tool in [
            "shell.run",
            "filesystem.write",
            "filesystem.edit",
            "filesystem.multi_edit",
            "web.fetch",
        ] {
            assert!(
                build.contains(&(tool.to_owned(), Asks)),
                "{tool}: {build:?}"
            );
        }
        assert!(
            build.iter().all(|(tool, _)| tool != "filesystem.read"),
            "{build:?}"
        );
        // Preauthorized tools never ask.
        assert!(
            build.iter().all(|(tool, _)| tool != "feedback.report"),
            "{build:?}"
        );

        // A step's allowlist narrows the preview to its tools.
        assert_eq!(
            preview(
                Some(BUILD_AGENT),
                Some(&["filesystem.read", "shell.run"]),
                ""
            ),
            vec![("shell.run".to_owned(), Asks)]
        );

        // The plan agent cannot write and runs only the commands it allows.
        let plan = preview(Some(PLAN_AGENT), None, "");
        assert!(plan.iter().all(|(tool, _)| tool != "shell.run"), "{plan:?}");
        assert!(
            plan.iter().all(|(tool, _)| tool != "filesystem.write"),
            "{plan:?}"
        );

        // Rules decide: an exact `ask`, an allowed fallback with an `ask` exception, an
        // allowed category.
        let configured = preview(
            Some(BUILD_AGENT),
            Some(&["shell.run", "filesystem.write", "workflow.run"]),
            "[agent.build.tools]\n\"shell.run\" = true\n\"filesystem.write\" = true\n\"workflow.run\" = true\n\
             [agent.build.permission]\ncommand = { \"*\" = \"allow\", \"git push *\" = \"ask\" }\n\
             write = { \"**\" = \"allow\" }\n\
             [agent.build.permission.tools]\n\"workflow.run\" = \"ask\"\n",
        );
        assert_eq!(
            configured,
            vec![
                ("shell.run".to_owned(), MayAsk),
                ("workflow.run".to_owned(), Asks),
            ]
        );

        // An unknown agent is refused rather than guessed.
        let refused = approval_preview_response(bcode_agent_profile::PreviewToolApprovalsRequest {
            agent_id: Some("nobody".to_owned()),
            tool_allowlist: None,
            effective_config_toml: None,
        })
        .expect_err("an unknown agent is refused");
        assert_eq!(refused.service_code(), Some("invalid_preview"));
    }

    #[test]
    fn a_profile_preauthorization_applies_only_to_its_profile_and_tools_and_yields_to_rules() {
        let _guard = ENV_LOCK.lock().unwrap();
        let root = unique_temp_dir();
        let _state = StateGuard::set(&root.join("missing-permissions.toml"));
        let defaults = manifest_defaults().unwrap();
        let assistant = "bcode.code-review.assistant";
        assert!(defaults.profile_preauthorizations[assistant].contains(&DELEGATE_TOOL.to_owned()));
        let decide = |profile: Option<&str>, tool: &str, config: &str| {
            evaluate_tool(&EvaluateToolCallRequest {
                client_profile: profile.map(str::to_owned),
                claimed: false,
                session_id: SessionId::new(),
                agent_id: BUILD_AGENT.into(),
                tool_name: tool.into(),
                operation: bcode_agent_profile::ToolPolicyOperation::Mutating,
                aliases: Vec::new(),
                requires_permission: true,
                policy_profile: None,
                cwd: Some("/tmp/project".into()),
                authorized_worktree: None,
                effective_config_toml: Some(Box::new(config.to_owned())),
            })
            .decision
        };
        assert_eq!(
            decide(Some(assistant), DELEGATE_TOOL, ""),
            AgentDecision::Allow
        );
        assert_eq!(decide(None, DELEGATE_TOOL, ""), AgentDecision::Ask);
        assert_eq!(
            decide(Some("app.reader"), DELEGATE_TOOL, ""),
            AgentDecision::Ask
        );
        assert_eq!(
            decide(Some(assistant), "harness.interrupt", ""),
            AgentDecision::Ask
        );
        for (config, expected) in [
            (
                "[agent.build.permission.tools]\n\"harness.delegate\" = \"ask\"\n",
                AgentDecision::Ask,
            ),
            (
                "[agent.build.permission.tools]\n\"harness.delegate\" = \"deny\"\n",
                AgentDecision::Deny,
            ),
            (
                "[agent.build.tools]\n\"harness.delegate\" = false\n",
                AgentDecision::Deny,
            ),
        ] {
            assert_eq!(
                decide(Some(assistant), DELEGATE_TOOL, config),
                expected,
                "{config}"
            );
        }
    }

    #[test]
    fn effective_config_declarative_disable_wins_over_manifest_defaults() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let root = unique_temp_dir();
        let _state = StateGuard::set(&root.join("missing-permissions.toml"));

        let effective = r#"
[agent.plan]
tools = { "filesystem.write" = false, "filesystem.edit" = false, "question" = false }
"#;
        let Policy {
            agents: config,
            tools: tools_config,
            ..
        } = Policy::load(Some(effective));
        let mut plan = agent_config(&config, PLAN_AGENT);
        apply_tool_selection(&mut plan, &tools_config, &[]);
        let tools = active_tools_for(&plan);

        assert!(!tools.contains(&"filesystem.write".to_string()));
        assert!(!tools.contains(&"filesystem.edit".to_string()));
        assert!(
            !tools.contains(&"question".to_string()),
            "an explicit declarative disable must win over manifest defaults"
        );
    }

    #[test]
    fn effective_config_applies_runtime_permission_state_layer() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let root = unique_temp_dir();
        std::fs::create_dir_all(&root).expect("temp root should be created");
        let state_path = root.join("permissions.toml");
        std::fs::write(
            &state_path,
            r#"
[agent.build.permission]
read = { "**" = "allow" }
"#,
        )
        .expect("state should be written");
        let _state = StateGuard::set(&state_path);

        let effective = r#"
[agent.build]
tools = { "filesystem.read" = true }
[agent.build.permission]
read = { "**" = "ask" }
"#;
        let request = EvaluateToolCallRequest {
            client_profile: None,
            claimed: false,
            session_id: SessionId::new(),
            agent_id: BUILD_AGENT.to_string(),
            tool_name: "filesystem.read".to_string(),
            operation: bcode_agent_profile::ToolPolicyOperation::Read {
                paths: vec!["/tmp/project/file".to_string()],
            },
            aliases: vec!["read".to_string()],
            requires_permission: true,
            policy_profile: None,
            cwd: Some("/tmp/project".to_string()),
            authorized_worktree: None,
            effective_config_toml: Some(Box::new(effective.to_string())),
        };

        assert_eq!(
            evaluate_tool(&request).decision,
            AgentDecision::Allow,
            "runtime permissions state must override declarative rules on the effective-config path"
        );

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn effective_config_without_agent_table_uses_builtin_defaults() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let root = unique_temp_dir();
        let _state = StateGuard::set(&root.join("missing-permissions.toml"));

        let config = Policy::load(Some("[tools]\ndefault = \"agent\"\n")).agents;

        assert_eq!(config, default_config());
    }

    #[test]
    fn effective_config_path_matches_direct_composition() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let root = unique_temp_dir();
        std::fs::create_dir_all(&root).expect("temp root should be created");
        let state_path = root.join("permissions.toml");
        std::fs::write(
            &state_path,
            r#"
[agent.plan.permission]
command = { "cargo check *" = "allow" }
"#,
        )
        .expect("state should be written");
        let _state = StateGuard::set(&state_path);

        let effective = r##"
[agent.plan]
accent = "#6b7280"
tools = { "filesystem.read" = true }
"##;

        let from_effective = Policy::load(Some(effective)).agents;
        let declarative = toml::from_str::<Value>(effective).expect("declarative TOML parses");
        let state = bcode_config::load_permissions_state_value().expect("state");
        let (from_composition, _) = compose_agent_policy(&declarative, state.as_ref());

        std::fs::remove_dir_all(&root).ok();

        assert_eq!(
            from_effective, from_composition,
            "the effective-config path must apply the same layering as direct composition"
        );

        let plan = agent_config(&from_effective, PLAN_AGENT);
        assert_eq!(
            plan.permission.command.get("cargo check *"),
            Some(&Action::Allow),
            "runtime state rules must survive the effective-config path"
        );
        assert!(
            plan.tools.get("question").copied().unwrap_or_default(),
            "manifest defaults must survive the effective-config path"
        );
    }

    #[test]
    fn a_command_denied_for_good_stays_denied_under_every_layer() {
        let decide = |state: &str, command: &str| {
            let declarative: Value = toml::from_str(
                r#"
[agent.build.permission]
command = { "curl *" = "deny" }
command_policy = { version = 1, layers = [
  { command = { "*" = "allow" } },
  { command = { "git push *" = "deny" } },
] }
"#,
            )
            .expect("declarative config");
            let state: Value = toml::from_str(state).expect("runtime state");
            let (config, _) = compose_agent_policy(&declarative, Some(&state));
            let request = EvaluateToolCallRequest {
                client_profile: None,
                claimed: false,
                session_id: SessionId::new(),
                agent_id: BUILD_AGENT.to_owned(),
                tool_name: "shell.run".to_owned(),
                operation: bcode_agent_profile::ToolPolicyOperation::Command {
                    command: Some(command.to_owned()),
                    working_directory: None,
                    analysis: bcode_shell_command_analysis::analyze(
                        &bcode_shell_command_analysis_models::ShellAnalysisRequest::posix(command),
                    )
                    .ok(),
                    analysis_error: None,
                },
                aliases: Vec::new(),
                requires_permission: true,
                policy_profile: None,
                cwd: Some("/tmp/project".to_owned()),
                authorized_worktree: None,
                effective_config_toml: None,
            };
            let agent = agent_config(&config, BUILD_AGENT);
            bcode_agent_policy::evaluate_tool_call(&agent, &request, Path::new("/tmp/project"))
                .response
                .decision
        };
        let state = r#"
[agent.build.permission]
command = { "rm *" = "deny", "git push origin *" = "allow" }
command_patterns = { "docker <options>* prune" = "deny" }
"#;
        for (command, expected) in [
            ("rm x", AgentDecision::Deny),
            ("ls && rm x", AgentDecision::Deny),
            ("docker prune", AgentDecision::Deny),
            ("ls", AgentDecision::Allow),
            // A declarative denial of the base keeps giving way to the layer that allows all.
            ("curl https://x.test", AgentDecision::Allow),
            // A remembered approval lifts no layer's denial.
            ("git push origin main", AgentDecision::Deny),
        ] {
            assert_eq!(decide(state, command), expected, "{command}");
        }
        let taken_back = "[agent.build.permission]\ncommand = { \"rm *\" = \"allow\" }\n";
        assert_eq!(decide(taken_back, "rm x"), AgentDecision::Allow);
    }

    /// The answer to `build` about a call of a tool of Bcode, with the aliases that the server
    /// sends: the tool's own name, its category and what its plugin declares.
    fn answer(
        effective: Option<&str>,
        state: &str,
        tool: &str,
        operation: ToolPolicyOperation,
    ) -> EvaluateToolCallResponse {
        let aliases: &[&str] = match tool {
            "shell.run" => &["shell.run", "command", "shell"],
            "filesystem.edit" => &["filesystem.edit", "edit"],
            "filesystem.write" => &["filesystem.write", "write"],
            _ => &[tool, "read"],
        };
        answer_as(BUILD_AGENT, effective, state, tool, aliases, operation)
    }

    fn answer_as(
        agent: &str,
        effective: Option<&str>,
        state: &str,
        tool: &str,
        aliases: &[&str],
        operation: ToolPolicyOperation,
    ) -> EvaluateToolCallResponse {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = unique_temp_dir();
        std::fs::create_dir_all(&root).expect("directory");
        let path = root.join("permissions.toml");
        std::fs::write(&path, state).expect("state");
        let _state = StateGuard::set(&path);
        let response = evaluate_tool(&EvaluateToolCallRequest {
            client_profile: None,
            claimed: false,
            session_id: SessionId::new(),
            agent_id: agent.to_owned(),
            tool_name: tool.to_owned(),
            requires_permission: !only_reads(&operation),
            operation,
            aliases: aliases.iter().map(|&alias| alias.to_owned()).collect(),
            policy_profile: None,
            cwd: Some("/work".to_owned()),
            authorized_worktree: None,
            effective_config_toml: effective.map(|text| Box::new(text.to_owned())),
        });
        std::fs::remove_dir_all(root).expect("cleanup");
        response
    }

    fn command(source: &str) -> ToolPolicyOperation {
        ToolPolicyOperation::Command {
            command: Some(source.to_owned()),
            working_directory: None,
            analysis: bcode_shell_command_analysis::analyze(
                &bcode_shell_command_analysis_models::ShellAnalysisRequest::posix(source),
            )
            .ok(),
            analysis_error: None,
        }
    }

    fn edit(path: &str) -> ToolPolicyOperation {
        ToolPolicyOperation::Write {
            paths: vec![path.to_owned()],
            category: "edit".to_owned(),
        }
    }

    fn read(path: &str) -> ToolPolicyOperation {
        ToolPolicyOperation::Read {
            paths: vec![path.to_owned()],
        }
    }

    const RULES: &str = r#"
[agent.build.permission]
command = { "*" = "allow", "git push*" = "deny" }
edit = { "**" = "allow", "/work/locked" = "deny" }
read = { "/work/.env" = "deny" }
"#;

    #[test]
    fn an_unreadable_rule_leaves_the_others_and_makes_every_change_ask() {
        use AgentDecision::{Allow, Ask, Deny};
        let mistyped = RULES.replace("\"/work/locked\" = \"deny\"", "\"/work/locked\" = \"dney\"");
        let broken_state = [
            // A mistyped action, and a pattern that is no glob.
            "[agent.build.permission]\ncommand = { \"ls\" = \"alow\" }\n",
            "[agent.build.permission]\nedit = { \"/work/[secret\" = \"deny\" }\n",
        ];
        let cases = std::iter::once((mistyped.as_str(), ""))
            .chain(broken_state.into_iter().map(|state| (RULES, state)));
        for (effective, state) in cases {
            let decide = |tool: &str, operation| {
                let response = answer(Some(effective), state, tool, operation);
                let problem = response.configuration_problem.expect("the problem");
                assert!(!problem.contains('\n'), "{problem}");
                response.decision
            };
            assert_eq!(decide("shell.run", command("ls")), Ask, "{state}");
            assert_eq!(decide("shell.run", command("git push")), Deny, "{state}");
            assert_eq!(decide("filesystem.edit", edit("/work/a")), Ask, "{state}");
            assert_eq!(decide("filesystem.edit", edit("/work/locked")), {
                if state.is_empty() { Ask } else { Deny }
            });
            assert_eq!(decide("filesystem.read", read("/work/a")), Allow, "{state}");
            assert_eq!(
                decide("filesystem.read", read("/work/.env")),
                Deny,
                "{state}"
            );
        }
        // With a configuration that can be read, nothing changes.
        let response = answer(Some(RULES), "", "shell.run", command("ls"));
        assert_eq!(response.decision, Allow);
        assert_eq!(response.configuration_problem, None);
    }

    #[test]
    fn an_unreadable_effective_configuration_asks_before_every_change() {
        let response = answer(Some("broken ="), "", "filesystem.edit", edit("/work/a"));
        assert_eq!(response.decision, AgentDecision::Ask);
        let allowed = "[agent.build.permission]\nedit = { \"**\" = \"allow\" }\n";
        let response = answer(
            Some("broken ="),
            allowed,
            "filesystem.edit",
            edit("/work/a"),
        );
        assert_eq!(response.decision, AgentDecision::Ask);
        // No answer given beforehand, or remembered, takes the place of a person's.
        assert!(response.uncertain);
        assert_eq!(response.remember_options, Vec::new());
        assert!(response.reason.expect("reason").contains("cannot be read"));
    }

    #[test]
    fn an_agent_that_nobody_attends_is_refused_changes_under_an_unreadable_rule() {
        let effective = RULES.replace(
            "[agent.build.permission]",
            "[agent.build.permission]\nrefuse_instead_of_asking = true",
        );
        let state = "[agent.build.permission]\nedit = { \"**\" = 1 }\n";
        let response = answer(Some(&effective), state, "filesystem.edit", edit("/work/a"));
        assert_eq!(response.decision, AgentDecision::Deny);
        assert!(response.never_asks && !response.would_ask && !response.uncertain);
        // A rule that would ask does not leave the question to an approval given beforehand.
        let asking = effective.replace("\"**\" = \"allow\"", "\"**\" = \"ask\"");
        for (state, is_broken) in [(state, true), ("", false)] {
            let response = answer(Some(&asking), state, "filesystem.edit", edit("/work/a"));
            assert_eq!(response.decision, AgentDecision::Deny);
            assert!(response.never_asks && !response.uncertain);
            assert_eq!(response.would_ask, !is_broken);
            let reason = response.reason.expect("reason");
            assert_eq!(reason.contains("cannot be read"), is_broken, "{reason}");
        }
        let response = answer(Some(&effective), state, "filesystem.read", read("/work/a"));
        assert_eq!(response.decision, AgentDecision::Allow);
    }

    #[test]
    fn a_mistyped_action_in_a_command_layer_leaves_the_other_restrictions() {
        use AgentDecision::{Allow, Deny};
        let effective = RULES.replace(
            "[agent.build.permission]",
            "[agent.build.permission]\nrefuse_instead_of_asking = true",
        ) + r#"
[agent.build.permission.command_policy]
version = 1
layers = [{ command = { "cargo *" = "dney" } }]
"#;
        let decide = |tool: &str, operation| {
            let response = answer(Some(&effective), "", tool, operation);
            let problem = response.configuration_problem.expect("the problem");
            assert_eq!(problem.matches("in bcode.toml").count(), 1, "{problem}");
            assert!(problem.contains("`agent.build.permission.command_policy`"));
            assert!(response.never_asks && !response.would_ask);
            response.decision
        };
        assert_eq!(decide("filesystem.read", read("/work/.env")), Deny);
        assert_eq!(decide("filesystem.read", read("/work/a")), Allow);
        assert_eq!(decide("shell.run", command("ls")), Deny);
        let denied = answer(Some(&effective), "", "shell.run", command("git push"));
        assert_eq!(denied.decision, Deny);
        let rule = denied.shell.expect("the rule").matched_rule;
        assert_eq!(rule, "git push*");
    }

    #[test]
    fn reading_asks_when_the_unreadable_entry_could_forbid_it() {
        use AgentDecision::{Allow, Ask, Deny};
        let config = |entry: &str| format!("{RULES}{entry}\n");
        for (effective, state, expected) in [
            (
                RULES,
                "[agent.build.permission]\nread = { \"/work/b\" = \"dney\" }\n",
                Ask,
            ),
            (
                RULES,
                "[agent.build.permission]\nread = { \"/work/[b\" = \"deny\" }\n",
                Ask,
            ),
            (
                RULES,
                "[agent.build.permission]\nexternal_directory = \"dney\"\n",
                Ask,
            ),
            (
                RULES,
                "[agent.build.permission]\ntools = { \"a.b\" = \"dney\" }\n",
                Ask,
            ),
            (RULES, "[agent.build.tools]\nread = \"no\"\n", Ask),
            (&config("[tools]\ndisabled = 3"), "", Ask),
            (RULES, "agent = 3\n", Ask),
            (RULES, "agent.build = 3\n", Ask),
            (RULES, "agent.build.permission = 3\n", Ask),
            (RULES, "agent.plan.permission = 3\n", Ask),
            (
                RULES,
                "[agent.build.permission]\nwrite = { \"/work/b\" = \"dney\" }\n",
                Allow,
            ),
            // Of a file that is not TOML nothing is known.
            (RULES, "not toml", Ask),
            (RULES, "[agent.build.permission\n", Ask),
        ] {
            let decide = |tool: &str, operation| {
                let response = answer(Some(effective), state, tool, operation);
                assert!(response.configuration_problem.is_some());
                response.decision
            };
            assert_eq!(
                decide("filesystem.read", read("/work/a")),
                expected,
                "{state}"
            );
            assert_eq!(
                decide("filesystem.read", read("/work/.env")),
                Deny,
                "{state}"
            );
            assert_eq!(decide("filesystem.edit", edit("/work/a")), Ask, "{state}");
            // A search is a read: a problem that concerns only changes does not make it ask.
            let search = |path: &str| ToolPolicyOperation::Search {
                paths: vec![path.to_owned()],
            };
            assert_eq!(decide("Grep", search("/work/src")), expected, "{state}");
            assert_eq!(decide("Grep", search("/work")), Deny, "{state}");
            // What Bcode saved for the session itself stays readable, unless a rule denies it.
            let saved = |path: &str| ToolPolicyOperation::ReadSessionArtifact {
                paths: vec![path.to_owned()],
            };
            assert_eq!(decide("artifact.read", saved("/saved/a")), Allow, "{state}");
            assert_eq!(
                decide("artifact.read", saved("/work/.env")),
                Deny,
                "{state}"
            );
        }
        // The caller's configuration is no TOML, so the denial of `/work/.env` is lost.
        let response = answer(Some("broken ="), "", "filesystem.read", read("/work/.env"));
        assert_eq!(response.decision, Ask);
        // A part that holds no rules is no reason to ask before reading.
        let other = config("[tui]\ntheme = 3");
        let response = answer(Some(&other), "", "filesystem.read", read("/work/a"));
        assert!(response.configuration_problem.is_some());
        assert_eq!(response.decision, Allow);
    }

    #[test]
    fn an_unreadable_entry_leaves_the_other_remembered_denials_under_every_layer() {
        use AgentDecision::{Ask, Deny};
        let layered = r#"
[agent.build.permission]
command_policy = { version = 1, layers = [{ command = { "*" = "allow" } }] }
"#;
        let state = r#"
[agent.build.permission]
command = { "rm *" = "deny", "ls" = "alow" }
command_patterns = { "docker <options>* prune" = "deny" }
edit = { "/work/locked" = "deny" }
"#;
        let decide = |tool: &str, operation| {
            let response = answer(Some(layered), state, tool, operation);
            let problem = response.configuration_problem.expect("the problem");
            assert!(problem.contains("`agent.build.permission.command.ls`"));
            response.decision
        };
        assert_eq!(decide("shell.run", command("rm x")), Deny);
        assert_eq!(decide("shell.run", command("docker prune")), Deny);
        assert_eq!(decide("filesystem.edit", edit("/work/locked")), Deny);
        assert_eq!(decide("shell.run", command("ls")), Ask);
    }

    #[test]
    fn a_tool_that_is_off_by_its_alias_or_its_name_is_denied() {
        use AgentDecision::{Allow, Deny};
        // The built-in defaults turn the tool on by its name.
        for (tools, expected) in [
            ("edit = false", Deny),
            ("edit = true\n\"filesystem.edit\" = false", Deny),
            ("edit = false\n\"filesystem.edit\" = true", Allow),
            ("edit = true", Allow),
        ] {
            let state = format!("[agent.build.tools]\n{tools}\n");
            let response = answer(Some(RULES), &state, "filesystem.edit", edit("/work/a"));
            assert_eq!(response.decision, expected, "{tools}");
        }
    }

    #[test]
    fn a_tool_of_bcode_that_is_off_or_not_selected_is_denied() {
        use AgentDecision::Deny;
        for (tool, operation) in [
            ("shell.run", command("ls")),
            ("filesystem.read", read("/work/a")),
        ] {
            for selection in [
                format!("[agent.build.tools]\n\"{tool}\" = false\n"),
                format!("[tools]\ndisabled = [\"{tool}\"]\n"),
                "[tools]\ndefault = \"none\"\n".to_owned(),
            ] {
                let effective = format!("{RULES}{selection}");
                let response = answer(Some(&effective), "", tool, operation.clone());
                assert_eq!(response.decision, Deny, "{tool}: {selection}");
            }
        }
    }

    #[test]
    fn a_native_tool_with_the_name_of_its_category_is_off_with_the_category() {
        use AgentDecision::{Allow, Deny};
        for (tool, aliases, operation) in [
            // As Antigravity names it.
            ("edit", ["filesystem.edit", "edit"], edit("/work/a")),
            ("read", ["filesystem.read", "read"], read("/work/a")),
        ] {
            let decide = |effective: &str, state: &str| {
                let operation = operation.clone();
                let effective = Some(effective);
                answer_as(BUILD_AGENT, effective, state, tool, &aliases, operation).decision
            };
            assert_eq!(decide(RULES, ""), Allow, "{tool}");
            for name in [tool, aliases[0]] {
                let state = format!("[agent.build.tools]\n\"{name}\" = false\n");
                for selection in ["", "[tools]\ndefault = \"all\"\n"] {
                    let effective = format!("{RULES}{selection}");
                    assert_eq!(decide(&effective, &state), Deny, "{tool}: {name}");
                }
            }
        }
        let none = format!("{RULES}[tools]\ndefault = \"none\"\n");
        let aliases = ["filesystem.read", "read"];
        let response = answer_as(
            BUILD_AGENT,
            Some(&none),
            "",
            "read",
            &aliases,
            read("/work/a"),
        );
        assert_eq!(response.decision, Allow);
    }

    #[test]
    fn a_name_that_a_native_tool_shares_with_bcode_does_not_turn_it_on_again() {
        use AgentDecision::{Allow, Deny};
        const PLAN: &str = "[agent.plan.permission]\nedit = { \"**\" = \"allow\" }\n";
        const DISABLED: &str = "[tools]\ndisabled = [\"filesystem.edit\"]\n";
        const ALL: &str = "[tools]\ndefault = \"all\"\n";
        const NONE: &str = "[tools]\ndefault = \"none\"\n";
        const ONLY_EDIT: &str = "[tools]\ndefault = \"none\"\nenabled = [\"filesystem.edit\"]\n";
        const EDIT_ON: &str = "edit = true\n\"filesystem.edit\" = false";
        const EDIT_OFF: &str = "edit = false\n\"filesystem.edit\" = true";
        for (agent, selection, tools, expected) in [
            (BUILD_AGENT, "", EDIT_OFF, Deny),
            (BUILD_AGENT, "", EDIT_ON, Deny),
            (BUILD_AGENT, ALL, EDIT_ON, Deny),
            (PLAN_AGENT, "", "edit = true", Deny),
            (BUILD_AGENT, DISABLED, "edit = true", Deny),
            (BUILD_AGENT, NONE, "edit = true", Deny),
            (BUILD_AGENT, "", "edit = true", Allow),
            (BUILD_AGENT, ALL, "edit = true", Allow),
            (BUILD_AGENT, ONLY_EDIT, "edit = true", Allow),
            (PLAN_AGENT, "", "\"filesystem.edit\" = true", Allow),
            // This agent has no built-in map, so the category alone turns the tool on.
            ("custom", "", "edit = true", Allow),
        ] {
            let effective = format!("{RULES}{PLAN}{selection}");
            let state = format!(
                "[agent.{agent}.tools]\n{tools}\n\
                 [agent.custom.permission]\nedit = {{ \"**\" = \"allow\" }}\n"
            );
            // `Edit` belongs to the native tool alone, and has no entry here.
            for tool in ["edit", "Edit"] {
                let aliases = ["filesystem.edit", "edit"];
                let operation = edit("/work/a");
                let response =
                    answer_as(agent, Some(&effective), &state, tool, &aliases, operation);
                assert_eq!(
                    response.decision, expected,
                    "{tool} of {agent}: {selection}{tools}"
                );
            }
        }
        let own = answer_as(
            BUILD_AGENT,
            Some(RULES),
            "[agent.build.tools]\nEdit = true\nedit = false\n",
            "Edit",
            &["filesystem.edit", "edit"],
            edit("/work/a"),
        );
        assert_eq!(own.decision, Allow);
    }

    #[test]
    fn tools_that_change_files_ask_while_all_tools_are_on() {
        use AgentDecision::Ask;
        let all = "[tools]\ndefault = \"all\"\n";
        let write = ToolPolicyOperation::Write {
            paths: vec!["/work/a".to_owned()],
            category: "write".to_owned(),
        };
        for (tool, category, operation) in [
            ("filesystem.write", "write", write),
            ("filesystem.edit", "edit", edit("/work/a")),
        ] {
            let aliases = [tool, category];
            // The built-in map of `plan` turns them off, and `all` selects them again.
            let plan = answer_as(PLAN_AGENT, Some(all), "", tool, &aliases, operation.clone());
            assert_eq!(plan.decision, Ask, "{tool}");
            // So it does with a map of the user; only `disabled` holds against `all`.
            let off = format!("{all}[agent.build.tools]\n\"{tool}\" = false\n");
            let build = answer(Some(&off), "", tool, operation);
            assert_eq!(build.decision, Ask, "{tool}");
        }
    }

    #[test]
    fn a_tool_with_a_disabled_alias_is_off_while_all_tools_are_on() {
        use AgentDecision::{Allow, Deny};
        for (selection, expected) in [
            ("", Allow),
            ("disabled = [\"filesystem.edit\"]", Deny),
            ("disabled = [\"edit\"]", Deny),
            // The tool's own name is more specific.
            (
                "disabled = [\"edit\"]\nenabled = [\"filesystem.edit\"]",
                Allow,
            ),
        ] {
            let effective = format!("{RULES}\n[tools]\ndefault = \"all\"\n{selection}\n");
            let response = answer(Some(&effective), "", "filesystem.edit", edit("/work/a"));
            assert_eq!(response.decision, expected, "{selection}");
        }
    }

    fn unique_temp_dir() -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!("bcode-default-agents-test-{nanos}"))
    }
}
