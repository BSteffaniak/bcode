#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Pi/OpenCode-style agent policy parsing and evaluation.

mod compiled_commands;
mod environment;
mod execution_views;
mod file_writes;
mod legacy_symbolic;
mod places;
mod refusal;
mod shell_files;
mod shell_subject;
mod word_patterns;

use compiled_commands::CompiledCommandLayer;
use places::Places;

pub use bcode_agent_policy_models::{
    Action, AgentConfig, AgentPermissionConfig, BUILD_AGENT, CommandPolicy, CommandPolicyLayer,
    PLAN_AGENT, PermissionConfig, default_external_directory_action, refuses_instead_of_asking,
};

use bcode_agent_profile::{
    AgentDecision, EvaluateToolCallRequest, EvaluateToolCallResponse, ShellPolicyDiagnostic,
    ShellPolicySubjectKind, ToolPolicyOperation,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Version of shell matching semantics included in pinned policy identities.
pub const SHELL_POLICY_SEMANTICS_VERSION: u32 = 11;

/// The rule of a command that no rule matches.
const MISSING_RULE: &str = "<missing-rule>";

/// Compiled command permission rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub pattern: String,
    pub action: Action,
    /// Rank among matching rules; higher wins. See [`rule_specificity`].
    pub specificity: usize,
}

/// Policy evaluation detail useful for debugging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyEvaluation {
    pub response: EvaluateToolCallResponse,
    /// The rule behind the decision, when one is named: usually its pattern. A tool rule is
    /// named by its tool ID, a shell redirection as `redirection:<path>`, and a shell command
    /// that no rule matches as `<missing-rule>`.
    pub matched_rule: Option<String>,
    /// The shell command or redirection target that decided a shell evaluation, or the path
    /// for which a path rule asked or denied.
    pub command_part: Option<String>,
    /// Whether the question is about the tool itself, so no other arguments avoid it.
    pub asks_for_tool: bool,
    /// Secret-safe command rule locators collected during evaluation.
    pub matches: Vec<bcode_agent_profile::PreviewCommandMatch>,
}

/// Secret-safe read-only preview. No command source, arguments, paths, or rule
/// text are copied into this public diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyPreview {
    /// The decision returned by normal tool-call evaluation.
    pub decision: AgentDecision,
    /// Whether evaluation named a rule. This can be `true` for a shell decision that no
    /// configured rule matched; see [`PolicyEvaluation::matched_rule`].
    pub matched_rule: bool,
    /// Matching configured command rules, without rule text or command values.
    pub matches: Vec<bcode_agent_profile::PreviewCommandMatch>,
}

/// Preview a normalized operation through the exact enforcement evaluation path.
#[must_use]
pub fn preview_tool_call(
    config: &AgentConfig,
    request: &EvaluateToolCallRequest,
    cwd: &Path,
) -> PolicyPreview {
    let result = evaluate_tool_call(config, request, cwd);
    PolicyPreview {
        decision: result.response.decision,
        matched_rule: result.matched_rule.is_some(),
        matches: result.matches,
    }
}

/// Return the built-in fallback plan/build config.
#[must_use]
pub fn default_config() -> AgentPermissionConfig {
    let mut agent = BTreeMap::new();
    agent.insert(
        BUILD_AGENT.to_string(),
        AgentConfig {
            accent: None,
            tools: BTreeMap::new(),
            permission: PermissionConfig {
                command: BTreeMap::from([("*".to_string(), Action::Ask)]),
                external_directory: Action::Allow,
                web: BTreeMap::from([("*".to_string(), Action::Ask)]),
                ..PermissionConfig::default()
            },
        },
    );
    agent.insert(
        PLAN_AGENT.to_string(),
        AgentConfig {
            accent: None,
            tools: BTreeMap::new(),
            permission: PermissionConfig {
                command: BTreeMap::from([
                    ("*".to_string(), Action::Deny),
                    ("cargo check".to_string(), Action::Allow),
                    ("cargo check *".to_string(), Action::Allow),
                    ("cargo test".to_string(), Action::Allow),
                    ("cargo test *".to_string(), Action::Allow),
                    ("git diff".to_string(), Action::Allow),
                    ("git diff *".to_string(), Action::Allow),
                    ("git status".to_string(), Action::Allow),
                    ("git status *".to_string(), Action::Allow),
                    ("ls".to_string(), Action::Allow),
                    ("ls *".to_string(), Action::Allow),
                    ("rg *".to_string(), Action::Allow),
                ]),
                external_directory: Action::Allow,
                web: BTreeMap::from([("*".to_string(), Action::Ask)]),
                ..PermissionConfig::default()
            },
        },
    );
    AgentPermissionConfig { agent }
}

/// Return an agent config from a loaded config, falling back to build/default config.
///
/// Its [`PermissionConfig::refuse_instead_of_asking`] is what [`refuses_instead_of_asking`]
/// resolves for the agent: set when it holds, and unset otherwise.
#[must_use]
pub fn agent_config(config: &AgentPermissionConfig, agent_id: &str) -> AgentConfig {
    let mut agent = config
        .agent
        .get(agent_id)
        .or_else(|| config.agent.get(BUILD_AGENT))
        .cloned()
        .unwrap_or_else(|| {
            default_config()
                .agent
                .remove(BUILD_AGENT)
                .unwrap_or_default()
        });
    agent.permission.refuse_instead_of_asking =
        refuses_instead_of_asking(&config.agent, agent_id).then_some(true);
    agent
}

/// Return the tool IDs that [`AgentConfig::tools`] explicitly enables.
///
/// Tools without an entry are not listed.
#[must_use]
pub fn active_tools_for(config: &AgentConfig) -> Vec<String> {
    config
        .tools
        .iter()
        .filter_map(|(tool, enabled)| enabled.then_some(tool.clone()))
        .collect()
}

/// Evaluate a Bcode tool call against an agent policy.
///
/// `cwd` must be absolute for the external directory rule to work; see [`is_external_path`].
///
/// A [`ToolPolicyOperation::Compound`] that is empty, nested, or longer than 32 operations is
/// denied. So is a [`ToolPolicyOperation::Process`] whose executable file name is not made of
/// ASCII letters, digits, `.`, `_` and `-`, that has more than 256 arguments or an argument
/// that exceeds 16 KiB or contains NUL, or that names more than 24 read paths, write paths and
/// URLs in total.
///
/// When an operation made only of web reads is asked about, the response lists its URLs and
/// proposes remembering the approval as `web` rules: for exactly those URLs or, when each has
/// a `scheme://host[:port]` origin without user information, for every URL that starts with
/// one of those origins followed by `/`.
///
/// When [`PermissionConfig::refuse_instead_of_asking`] is set, what would ask is denied, and what
/// would only be denied through uncertainty is denied for certain. Nothing else changes.
#[must_use]
pub fn evaluate_tool_call(
    config: &AgentConfig,
    request: &EvaluateToolCallRequest,
    cwd: &Path,
) -> PolicyEvaluation {
    evaluate_tool_call_with_own_tools(config, &config.tools, request, cwd)
}

/// Evaluate as [`evaluate_tool_call`] does, for an agent whose tool map was changed for this call.
///
/// `own_tools` is the map that the agent's configuration gives it. It decides whether the agent is
/// one that does not edit files, which denies shell commands that do; a selection of tools for
/// other reasons does not make it one.
#[must_use]
pub fn evaluate_tool_call_with_own_tools(
    config: &AgentConfig,
    own_tools: &BTreeMap<String, bool>,
    request: &EvaluateToolCallRequest,
    cwd: &Path,
) -> PolicyEvaluation {
    let result = evaluate_attended(config, own_tools, request, cwd);
    if config.permission.refuse_instead_of_asking == Some(true) {
        refusal::instead_of_asking(request, result)
    } else {
        result
    }
}

/// The evaluation for an agent whose questions somebody answers. The parts of a compound use it
/// too, so a question about one part never hides a denial of another.
fn evaluate_attended(
    config: &AgentConfig,
    own_tools: &BTreeMap<String, bool>,
    request: &EvaluateToolCallRequest,
    cwd: &Path,
) -> PolicyEvaluation {
    let mut result = evaluate_operation(config, own_tools, request, cwd);
    if result.response.decision != AgentDecision::Allow {
        name_targets(&mut result, request, cwd);
    }
    if result.response.decision == AgentDecision::Ask
        && let Some(urls) = web_operation_urls(&request.operation)
    {
        if urls.len() > 1 {
            result.response.reason = Some(format!(
                "{} agent asks before fetching {} web URLs",
                request.agent_id,
                urls.len()
            ));
        }
        result.response.remember_options = web_remember_options(&urls);
        result.response.resources = urls;
    }
    result
}

/// The URLs of an operation made only of web reads.
fn web_operation_urls(operation: &ToolPolicyOperation) -> Option<Vec<String>> {
    let operations = match operation {
        ToolPolicyOperation::Web { .. } => std::slice::from_ref(operation),
        ToolPolicyOperation::Compound { operations } => operations.as_slice(),
        _ => return None,
    };
    let mut urls = Vec::new();
    for operation in operations {
        match operation {
            ToolPolicyOperation::Web { url: Some(url) } if !url.trim().is_empty() => {
                if !urls.contains(url) {
                    urls.push(url.clone());
                }
            }
            _ => return None,
        }
    }
    (!urls.is_empty()).then_some(urls)
}

/// `scheme://host[:port]` of a URL, when it has one without user information.
fn url_origin_prefix(url: &str) -> Option<&str> {
    let scheme_end = url.find("://")?;
    let authority_start = scheme_end + 3;
    let authority_end = url[authority_start..]
        .find(['/', '?', '#'])
        .map_or(url.len(), |end| authority_start + end);
    let authority = &url[authority_start..authority_end];
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    Some(&url[..authority_end])
}

/// Remember choices for asked web URLs: allow exactly them, or allow their hosts.
fn web_remember_options(urls: &[String]) -> Vec<bcode_session_models::PermissionRememberOption> {
    use bcode_session_models::{
        PermissionRememberOption, PermissionRememberScope, PermissionRuleProposal,
    };
    let rule = |pattern: String| PermissionRuleProposal {
        category: "web".to_owned(),
        pattern,
        action: "allow".to_owned(),
    };
    let exact = urls
        .iter()
        .map(|url| rule(globset::escape(url)))
        .collect::<Vec<_>>();
    let mut hosts = Vec::new();
    for url in urls {
        let Some(prefix) = url_origin_prefix(url) else {
            return vec![PermissionRememberOption {
                scope: PermissionRememberScope::ExactUrls,
                rules: exact,
            }];
        };
        let pattern = format!("{}/*", globset::escape(prefix));
        if !hosts.contains(&pattern) {
            hosts.push(pattern);
        }
    }
    vec![
        PermissionRememberOption {
            scope: PermissionRememberScope::ExactUrls,
            rules: exact,
        },
        PermissionRememberOption {
            scope: PermissionRememberScope::Hosts,
            rules: hosts.into_iter().map(rule).collect(),
        },
    ]
}

fn evaluate_operation(
    config: &AgentConfig,
    own_tools: &BTreeMap<String, bool>,
    request: &EvaluateToolCallRequest,
    cwd: &Path,
) -> PolicyEvaluation {
    if matches!(request.operation, ToolPolicyOperation::Process { .. }) {
        return evaluate_process(config, own_tools, request, cwd);
    }
    if let ToolPolicyOperation::Compound { operations } = &request.operation {
        if operations.is_empty()
            || operations.len() > 32
            || operations
                .iter()
                .any(|operation| matches!(operation, ToolPolicyOperation::Compound { .. }))
        {
            return evaluation(
                AgentDecision::Deny,
                "invalid compound operation".into(),
                None,
                None,
            );
        }
        let mut outcome = evaluation(AgentDecision::Allow, String::new(), None, None);
        for operation in operations {
            let mut child = request.clone();
            child.operation = operation.clone();
            let result = evaluate_attended(config, own_tools, &child, cwd);
            if result.response.decision == AgentDecision::Deny {
                return result;
            }
            if result.response.decision == AgentDecision::Ask {
                let asks_for_tool = outcome.asks_for_tool || result.asks_for_tool;
                outcome = result;
                outcome.asks_for_tool = asks_for_tool;
            }
        }
        // A remembered choice for one child must never authorize the entire compound.
        outcome.matched_rule = None;
        outcome.matches.clear();
        outcome.command_part = None;
        outcome.response.shell = None;
        return outcome;
    }
    if tool_enabled(config, request) == Some(false) {
        return evaluation(
            AgentDecision::Deny,
            format!(
                "{} agent disabled tool {}",
                request.agent_id, request.tool_name
            ),
            None,
            None,
        );
    }

    if let Some(path) = external_path(config, request, cwd) {
        return match config.permission.external_directory {
            Action::Allow => evaluate_after_path(config, own_tools, request, cwd),
            Action::Ask => {
                // The question must not mask a denial.
                let path_decision = evaluate_after_path(config, own_tools, request, cwd);
                if path_decision.response.decision == AgentDecision::Deny {
                    return path_decision;
                }
                evaluation(
                    AgentDecision::Ask,
                    format!(
                        "{} agent asks before external directory access: {}",
                        request.agent_id, path
                    ),
                    None,
                    None,
                )
            }
            Action::Deny => evaluation(
                AgentDecision::Deny,
                format!(
                    "{} agent blocks external directory access: {}",
                    request.agent_id, path
                ),
                None,
                None,
            ),
        };
    }

    evaluate_after_path(config, own_tools, request, cwd)
}

fn evaluate_process(
    config: &AgentConfig,
    own_tools: &BTreeMap<String, bool>,
    request: &EvaluateToolCallRequest,
    cwd: &Path,
) -> PolicyEvaluation {
    let ToolPolicyOperation::Process {
        executable,
        arguments,
        working_directory,
        read_paths,
        write_paths,
        network_urls,
    } = &request.operation
    else {
        return evaluation(AgentDecision::Deny, "invalid process".into(), None, None);
    };
    let name = Path::new(executable)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        || arguments.len() > 256
        || arguments
            .iter()
            .any(|argument| argument.len() > 16_384 || argument.contains('\0'))
        || read_paths.len() + write_paths.len() + network_urls.len() > 24
    {
        return evaluation(
            AgentDecision::Deny,
            "invalid process operation".into(),
            None,
            None,
        );
    }
    let mut process = request.clone();
    process.tool_name = format!("process.{name}");
    process.aliases.clear();
    // Parent tool enablement never confers executable authority.
    if tool_enabled(config, &process) != Some(true) {
        return evaluation(
            AgentDecision::Deny,
            format!(
                "enable {} explicitly for literal subprocess execution",
                process.tool_name
            ),
            None,
            None,
        );
    }
    let mut operations = vec![ToolPolicyOperation::Mutating];
    let mut reads = read_paths.clone();
    if let Some(directory) = working_directory {
        reads.push(directory.clone());
    }
    operations.push(ToolPolicyOperation::Read { paths: reads });
    if !write_paths.is_empty() {
        operations.push(ToolPolicyOperation::Write {
            paths: write_paths.clone(),
            category: "write".into(),
        });
    }
    operations.extend(network_urls.iter().map(|url| ToolPolicyOperation::Web {
        url: Some(url.clone()),
    }));
    process.operation = ToolPolicyOperation::Compound { operations };
    evaluate_attended(config, own_tools, &process, cwd)
}

fn evaluate_after_path(
    config: &AgentConfig,
    own_tools: &BTreeMap<String, bool>,
    request: &EvaluateToolCallRequest,
    cwd: &Path,
) -> PolicyEvaluation {
    match &request.operation {
        ToolPolicyOperation::Process { .. } => evaluation(
            AgentDecision::Deny,
            "process requires resource admission".into(),
            None,
            None,
        ),
        ToolPolicyOperation::Compound { .. } => evaluation(
            AgentDecision::Deny,
            "invalid nested compound operation".into(),
            None,
            None,
        ),
        ToolPolicyOperation::Command { .. } => evaluate_shell(config, own_tools, request, cwd),
        ToolPolicyOperation::Web { .. } => evaluate_web_url(config, request),
        ToolPolicyOperation::Write { category, .. } => {
            evaluate_filesystem_path(config, request, &write_path_rules(config, category), cwd)
        }
        ToolPolicyOperation::Read { .. } | ToolPolicyOperation::ReadSessionArtifact { .. } => {
            evaluate_filesystem_path(config, request, &[&config.permission.read], cwd)
        }
        ToolPolicyOperation::Search { paths } => evaluate_search(config, request, paths, cwd),
        ToolPolicyOperation::ReadOnly | ToolPolicyOperation::Mutating => {
            let mut result = if matches!(request.operation, ToolPolicyOperation::ReadOnly) {
                evaluate_read_only(config, request)
            } else {
                evaluate_mutating_fallback(config, request)
            };
            result.asks_for_tool = result.response.decision == AgentDecision::Ask;
            result
        }
    }
}

fn write_path_rules<'a>(
    config: &'a AgentConfig,
    category: &str,
) -> Vec<&'a BTreeMap<String, Action>> {
    match category {
        "edit" => vec![&config.permission.edit],
        bcode_agent_profile::WRITE_AND_EDIT_CATEGORY => {
            vec![&config.permission.write, &config.permission.edit]
        }
        _ => vec![&config.permission.write],
    }
}

fn evaluate_web_url(config: &AgentConfig, request: &EvaluateToolCallRequest) -> PolicyEvaluation {
    let url = url_argument(request).unwrap_or("*");
    let rules = compile_path_rules(&config.permission.web);
    if let Some(rule) = matching_path_rule(&rules, url) {
        return match rule.action {
            Action::Allow => evaluation(
                AgentDecision::Allow,
                String::new(),
                Some(rule.pattern.clone()),
                None,
            ),
            Action::Ask => evaluation(
                AgentDecision::Ask,
                format!("{} agent asks before web URL: {}", request.agent_id, url),
                Some(rule.pattern.clone()),
                None,
            ),
            Action::Deny => evaluation(
                AgentDecision::Deny,
                format!(
                    "{} agent denied web URL '{}' by rule '{}'",
                    request.agent_id, url, rule.pattern
                ),
                Some(rule.pattern.clone()),
                None,
            ),
        };
    }
    if tool_enabled(config, request) == Some(true) {
        evaluation(
            AgentDecision::Ask,
            format!("{} agent asks before web URL", request.agent_id),
            None,
            None,
        )
    } else {
        evaluation(
            AgentDecision::Deny,
            format!(
                "{} agent denied web URL access; enable the tool if web page reads are allowed",
                request.agent_id
            ),
            None,
            None,
        )
    }
}

/// The rule of `permission.tools` for the tool, with the name that it is for. Without a rule for
/// its own name, a tool is denied where one of its aliases is. For a [shared name](has_shared_name)
/// such a denial wins over the rule for the name.
fn tool_rule<'a>(
    config: &'a AgentConfig,
    request: &EvaluateToolCallRequest,
) -> Option<(&'a String, Action)> {
    let rules = &config.permission.tools;
    let rule = |name: &String| rules.get_key_value(name).map(|(name, rule)| (name, *rule));
    let own = rule(&request.tool_name);
    let denied = || {
        let mut aliases = request.aliases.iter().filter_map(rule);
        aliases.find(|(_, action)| *action == Action::Deny)
    };
    if has_shared_name(request) {
        denied().or(own)
    } else {
        own.or_else(denied)
    }
}

/// Which [tool rule](tool_rule) decided, and for a denial what the agent can do about it.
fn tool_rule_reason(request: &EvaluateToolCallRequest, name: &str, action: Action) -> String {
    let agent = &request.agent_id;
    if action == Action::Deny {
        format!(
            "the rule `\"{name}\" = \"deny\"` in permission.tools of the {agent} agent denies {}; \
             go on without it, or tell the user that this rule is in the way",
            request.tool_name
        )
    } else {
        format!("{agent} agent tool rule for {name}: {action:?}")
    }
}

/// A read-only operation is allowed unless a [tool rule](tool_rule) says to ask or deny.
fn evaluate_read_only(config: &AgentConfig, request: &EvaluateToolCallRequest) -> PolicyEvaluation {
    match tool_rule(config, request) {
        Some((name, action @ (Action::Ask | Action::Deny))) => evaluation(
            if action == Action::Ask {
                AgentDecision::Ask
            } else {
                AgentDecision::Deny
            },
            tool_rule_reason(request, name, action),
            Some(name.clone()),
            None,
        ),
        _ => evaluation(AgentDecision::Allow, String::new(), None, None),
    }
}

fn evaluate_mutating_fallback(
    config: &AgentConfig,
    request: &EvaluateToolCallRequest,
) -> PolicyEvaluation {
    if tool_enabled(config, request) == Some(true) {
        if let Some((name, action)) = tool_rule(config, request) {
            let decision = match action {
                Action::Allow => AgentDecision::Allow,
                Action::Ask => AgentDecision::Ask,
                Action::Deny => AgentDecision::Deny,
            };
            return evaluation(
                decision,
                tool_rule_reason(request, name, action),
                Some(name.clone()),
                None,
            );
        }
        // A claimed tool that changes state yet needs no permission is host-confirmed: its
        // application asks the person about each call, so asking here would ask twice.
        if request.claimed && !request.requires_permission {
            return evaluation(AgentDecision::Allow, String::new(), None, None);
        }
        evaluation(
            AgentDecision::Ask,
            format!(
                "{} agent asks before {}",
                request.agent_id, request.tool_name
            ),
            None,
            None,
        )
    } else {
        evaluation(
            AgentDecision::Deny,
            format!(
                "{} agent denied mutating tool {}; switch agents if implementation is needed",
                request.agent_id, request.tool_name
            ),
            None,
            None,
        )
    }
}

/// Judge a search as a read of its directories, and by the rules that can deny something below them
/// or ask about it. Without a directory, everything counts as below.
fn evaluate_search(
    config: &AgentConfig,
    request: &EvaluateToolCallRequest,
    paths: &[String],
    cwd: &Path,
) -> PolicyEvaluation {
    // The working directory by its whole name, as a directory: `/work/**` decides for it too.
    let paths: Vec<String> = paths
        .iter()
        .map(|path| match path.as_str() {
            "." if cwd.is_absolute() => cwd.join("").to_string_lossy().into_owned(),
            path => path.to_owned(),
        })
        .collect();
    let mut request = request.clone();
    request.operation = ToolPolicyOperation::Search {
        paths: paths.clone(),
    };
    let result = evaluate_filesystem_path(config, &request, &[&config.permission.read], cwd);
    if result.response.decision == AgentDecision::Deny {
        return result;
    }
    let mut places = places_for_request(&request, cwd);
    let rules = places.compile(&config.permission.read);
    let mut found = Vec::new();
    if paths.is_empty() {
        found.extend(rules.restricted_anywhere().map(|rule| (rule, None)));
    }
    for path in &paths {
        let place = places.find(path);
        let rule = rules.restricted_below(&mut places, &place);
        found.extend(rule.map(|rule| (rule, Some(path))));
    }
    let of = |wanted| found.iter().find(|((_, action), _)| *action == wanted);
    let Some(((pattern, action), path)) = of(Action::Deny).or_else(|| of(Action::Ask)) else {
        return result;
    };
    let directory = path.map_or("/", |path| path.as_str());
    let (agent, tool) = (&request.agent_id, &request.tool_name);
    let (decision, reason) = if *action == Action::Deny {
        (
            AgentDecision::Deny,
            format!(
                "{agent} agent denied {tool} in '{directory}': it could show files that the rule \
                 '{pattern}' denies; name a single file, or a directory without such files"
            ),
        )
    } else if result.response.decision == AgentDecision::Ask {
        return result;
    } else {
        (
            AgentDecision::Ask,
            format!(
                "{agent} agent asks before {tool} in '{directory}': it could show files that the \
                 rule '{pattern}' asks about"
            ),
        )
    };
    let pattern = Some((*pattern).to_owned());
    evaluation(decision, reason, pattern, path.cloned())
}

/// Judge each path by every table of rules in `tables`. The strictest of the rules that match
/// decides.
fn evaluate_filesystem_path(
    config: &AgentConfig,
    request: &EvaluateToolCallRequest,
    tables: &[&BTreeMap<String, Action>],
    cwd: &Path,
) -> PolicyEvaluation {
    let without_rule = || match (&request.operation, tool_rule(config, request)) {
        (ToolPolicyOperation::Write { .. }, _) => evaluate_mutating_fallback(config, request),
        (_, Some((_, Action::Deny))) => evaluate_read_only(config, request),
        _ => evaluation(AgentDecision::Allow, String::new(), None, None),
    };
    let by_rule = |(pattern, action): (&str, Action), path: &str| {
        let (decision, reason) = match action {
            Action::Allow => (AgentDecision::Allow, String::new()),
            Action::Ask => (
                AgentDecision::Ask,
                format!(
                    "{} agent asks before {} on {path}",
                    request.agent_id, request.tool_name
                ),
            ),
            Action::Deny => (
                AgentDecision::Deny,
                format!(
                    "{} agent denied {} on '{path}' by rule '{pattern}'",
                    request.agent_id, request.tool_name
                ),
            ),
        };
        let part = (action != Action::Allow).then(|| path.to_owned());
        evaluation(decision, reason, Some(pattern.to_owned()), part)
    };
    let mut places = places_for_request(request, cwd);
    let tables = tables
        .iter()
        .map(|rules| places.compile(rules))
        .collect::<Vec<_>>();
    candidate_paths(request)
        .iter()
        .flat_map(|path| {
            let place = places.find(path);
            tables
                .iter()
                .map(|rules| rules.judge(&mut places, &place))
                .reduce(|judgements, others| {
                    judgements
                        .into_iter()
                        .zip(others)
                        .map(|(judgement, other)| judgement.stricter(other))
                        .collect()
                })
                .unwrap_or_default()
                .into_iter()
                .filter_map(|judgement| {
                    judgement.rule.map_or_else(
                        || (!judgement.view.is_target()).then(without_rule),
                        |rule| Some(by_rule(rule, path)),
                    )
                })
                .collect::<Vec<_>>()
        })
        // The first of the strictest decisions counts.
        .reduce(|result, candidate| {
            if decision_priority(candidate.response.decision)
                > decision_priority(result.response.decision)
            {
                candidate
            } else {
                result
            }
        })
        .unwrap_or_else(without_rule)
}

/// Add to a question or refusal where the paths of the call lead, when their text does not say.
fn name_targets(result: &mut PolicyEvaluation, request: &EvaluateToolCallRequest, cwd: &Path) {
    let mut places = places_for_request(request, cwd);
    for path in candidate_paths(request) {
        if let Some(target) = places.find(&path).elsewhere() {
            let reason = result.response.reason.get_or_insert_default();
            if !reason.is_empty() {
                reason.push_str("; ");
            }
            reason.push_str(&path);
            reason.push_str(" leads to ");
            reason.push_str(&target.to_string_lossy());
        }
    }
}

/// What makes a policy ask before a path is read.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum AskCause<'a> {
    ExternalDirectory,
    Rule(&'a str),
}

/// Select the paths that an authorized read call may read of those it found.
///
/// `request` is the call as it was authorized: its read operations hold the paths it named, also
/// those that are parts of a compound.
/// The answers have the order of `paths`.
///
/// * A denied path is not readable, nor is any path when the tool is disabled.
/// * A path that asks is not readable, unless the call named a directory above it for which the
///   same rule asked. The call runs only because that question was answered with yes.
/// * A path is judged as the paths of a call are: by its text, by the place it names, and by the
///   place its symbolic links lead to. Approving a directory does not approve where links in it
///   lead.
#[must_use]
pub fn readable_paths(
    config: &AgentConfig,
    request: &EvaluateToolCallRequest,
    cwd: &Path,
    paths: &[String],
) -> Vec<bool> {
    if tool_enabled(config, request) == Some(false) {
        return vec![false; paths.len()];
    }
    let mut places = places_for_request(request, cwd);
    let rules = places.compile(&config.permission.read);
    let parts = match &request.operation {
        ToolPolicyOperation::Compound { operations } => operations.as_slice(),
        operation => std::slice::from_ref(operation),
    };
    let named = parts
        .iter()
        .filter_map(|part| match part {
            ToolPolicyOperation::Read { paths }
            | ToolPolicyOperation::ReadSessionArtifact { paths } => Some(paths),
            _ => None,
        })
        .flatten()
        .map(|path| {
            let place = places.find(path);
            let causes = ask_causes(config, &rules, &mut places, &place).unwrap_or_default();
            (place, causes)
        })
        .collect::<Vec<_>>();
    paths
        .iter()
        .map(|path| {
            let place = places.find(path);
            ask_causes(config, &rules, &mut places, &place).is_some_and(|causes| {
                causes.iter().all(|cause| {
                    let (view, _) = cause;
                    named.iter().any(|(above, answered)| {
                        place.path(*view).starts_with(above.path(*view)) && answered.contains(cause)
                    })
                })
            })
        })
        .collect()
}

/// The reasons to ask before a place is read, each with the view that has it, or `None` when
/// reading it is denied.
fn ask_causes<'r>(
    config: &AgentConfig,
    rules: &'r places::Rules,
    places: &mut Places,
    place: &places::Place,
) -> Option<BTreeSet<(places::View, AskCause<'r>)>> {
    let mut causes = BTreeSet::new();
    if place.is_outside() {
        match config.permission.external_directory {
            Action::Allow => {}
            Action::Ask => causes.extend(
                place
                    .views()
                    .filter(|view| place.is_outside_in(*view))
                    .map(|view| (view, AskCause::ExternalDirectory)),
            ),
            Action::Deny => return None,
        }
    }
    let text = place.path(places::View::Text).to_string_lossy();
    let judgements = rules
        .judge(places, place)
        .into_iter()
        .chain([rules.judge_text(&text)]);
    for judgement in judgements {
        match judgement.rule {
            None | Some((_, Action::Allow)) => {}
            Some((pattern, Action::Ask)) => {
                causes.insert((judgement.view, AskCause::Rule(pattern)));
            }
            Some((_, Action::Deny)) => return None,
        }
    }
    Some(causes)
}

const fn decision_priority(decision: AgentDecision) -> u8 {
    match decision {
        AgentDecision::Allow => 0,
        AgentDecision::Ask => 1,
        AgentDecision::Deny => 2,
    }
}

fn url_argument(request: &EvaluateToolCallRequest) -> Option<&str> {
    match &request.operation {
        ToolPolicyOperation::Web { url } => url.as_deref(),
        _ => None,
    }
}

#[derive(Debug)]
struct ShellSubjectDecision {
    action: Action,
    rule: Rule,
    candidate: String,
    subject: String,
    span: Option<bcode_shell_command_analysis_models::ShellSourceSpan>,
    kind: ShellPolicySubjectKind,
    locator: Option<(usize, bool, usize)>,
    /// Whether a restriction view decided instead of the command as written.
    restriction_view: bool,
    /// Whether the decision rests on an argument that is not known, without a rule match that
    /// says so.
    possible: bool,
}

// Defaults restrict the original subject only. Reapplying a catch-all after
// dropping a prefix would invalidate an explicitly authorized original command.
fn applies_to_subject(rule: &Rule, restriction_only: bool) -> bool {
    !restriction_only || !is_catch_all(rule)
}

fn is_catch_all(rule: &Rule) -> bool {
    rule.pattern.chars().all(|ch| ch == '*')
}

/// Whether a rule for certain commands denies this one, whatever else the program contains.
fn is_denied_by_name(result: &ShellSubjectDecision, certain: bool) -> bool {
    let pattern = result.rule.pattern.as_str();
    certain
        && result.action == Action::Deny
        && !is_catch_all(&result.rule)
        && !matches!(pattern, "..." | MISSING_RULE)
}

/// Indexes of the layer's legacy rules that match any candidate of the subject.
fn matching_legacy_rules(
    layer: &CompiledCommandLayer,
    subject: &shell_subject::Subject<'_>,
) -> BTreeSet<usize> {
    subject
        .candidates
        .iter()
        .flat_map(|candidate| {
            layer
                .legacy_candidates(candidate)
                .filter(move |(_, rule)| glob_matches(&rule.pattern, candidate))
                .map(|(index, _)| index)
        })
        .collect()
}

/// The last matching layer decides. In a restriction view, the last layer with a command-specific
/// match does. If later layers match only through a catch-all, the last of them may relax that
/// decision to its own action, but restricts nothing: the original subject already obeys it. It
/// relaxes nothing behind variables that may change the command.
fn evaluate_ordered_subject(
    layers: &[CompiledCommandLayer],
    subject: &shell_subject::Subject<'_>,
    restriction_only: bool,
    classified: &[word_patterns::ClassifiedWords<'_>],
) -> ShellSubjectDecision {
    let mut winner: Option<(Rule, (usize, bool, usize))> = None;
    // The last catch-all after the winner, which replaces those between them.
    let mut catch_all = None;
    // Environment assignments are retained as facts; all layers match the effective command.
    for (layer_index, layer) in layers.iter().enumerate() {
        let legacy = matching_legacy_rules(layer, subject)
            .into_iter()
            .map(|index| (layer.legacy[index].clone(), (layer_index, false, index)));
        let word = classified[layer_index]
            .matching()
            .into_iter()
            .chain(classified[layer_index].possible_restriction(Action::Deny))
            .chain(classified[layer_index].possible_restriction(Action::Ask))
            .map(|rule| {
                (
                    Rule {
                        pattern: rule.pattern.clone(),
                        action: rule.action,
                        specificity: usize::MAX,
                    },
                    (layer_index, true, rule.index),
                )
            });
        let Some(rule) = legacy
            .chain(word)
            .chain(
                legacy_symbolic::restrictions(layer, subject)
                    .map(|(index, rule)| (rule.clone(), (layer_index, false, index))),
            )
            .max_by_key(|(rule, _)| {
                (
                    applies_to_subject(rule, restriction_only),
                    action_precedence(rule.action),
                    rule.specificity,
                    rule.pattern.len(),
                )
            })
        else {
            continue;
        };
        if applies_to_subject(&rule.0, restriction_only) {
            winner = Some(rule);
            catch_all = None;
        } else {
            catch_all = Some(rule);
        }
    }
    if let (Some((inherited, _)), Some((relaxing, _))) = (&winner, &catch_all)
        && subject.inert_assignments
        && action_precedence(relaxing.action) < action_precedence(inherited.action)
    {
        winner = catch_all;
    }
    let locator = winner.as_ref().map(|(_, locator)| *locator);
    let mut rule = winner.map_or_else(
        || Rule {
            pattern: MISSING_RULE.to_owned(),
            action: if restriction_only {
                Action::Allow
            } else {
                Action::Deny
            },
            specificity: 0,
        },
        |(rule, _)| rule,
    );
    // A later exception cannot erase an earlier restriction whose applicability is unresolved.
    let mut locator = locator;
    for (index, layer) in layers.iter().enumerate() {
        for (rule_index, possible) in legacy_symbolic::restrictions(layer, subject) {
            if action_precedence(possible.action) > action_precedence(rule.action) {
                rule = possible.clone();
                locator = Some((index, false, rule_index));
            }
        }
        for action in [Action::Ask, Action::Deny] {
            if let Some(possible) = classified[index].possible_restriction(action)
                && action_precedence(action) > action_precedence(rule.action)
            {
                rule = Rule {
                    pattern: possible.pattern.clone(),
                    action,
                    specificity: usize::MAX,
                };
                locator = Some((index, true, possible.index));
            }
        }
    }
    let action = rule.action;
    ShellSubjectDecision {
        action,
        rule,
        candidate: subject.source.to_owned(),
        subject: subject.source.to_owned(),
        span: Some(subject.span),
        kind: ShellPolicySubjectKind::Command,
        locator,
        restriction_view: restriction_only,
        possible: false,
    }
}

fn preview_command_matches(
    layers: &[CompiledCommandLayer],
    restriction_only: bool,
    subject: &shell_subject::Subject<'_>,
    subject_index: usize,
    locator: Option<(usize, bool, usize)>,
    classified: &[word_patterns::ClassifiedWords<'_>],
) -> Vec<bcode_agent_profile::PreviewCommandMatch> {
    let mut matches = Vec::new();
    for (layer_index, layer) in layers.iter().enumerate() {
        for rule_index in matching_legacy_rules(layer, subject) {
            let rule = &layer.legacy[rule_index];
            let winning = locator == Some((layer_index, false, rule_index));
            // A catch-all counts in a restriction view only where it relaxed a restriction.
            if !winning && !applies_to_subject(rule, restriction_only) {
                continue;
            }
            matches.push(bcode_agent_profile::PreviewCommandMatch {
                subject_index: preview_index(subject_index),
                layer_index: preview_index(layer_index),
                rule_index: preview_index(rule_index),
                rule_kind: "command".to_owned(),
                winning,
                decision: agent_decision(rule.action),
                broad: rule.pattern.contains('*'),
                regex_flags: Vec::new(),
                uncertain: false,
            });
        }
        for (rule_index, rule) in legacy_symbolic::restrictions(layer, subject) {
            matches.push(bcode_agent_profile::PreviewCommandMatch {
                subject_index: preview_index(subject_index),
                layer_index: preview_index(layer_index),
                rule_index: preview_index(rule_index),
                rule_kind: "command".to_owned(),
                winning: locator == Some((layer_index, false, rule_index)),
                decision: agent_decision(rule.action),
                broad: rule.pattern.contains('*'),
                regex_flags: Vec::new(),
                uncertain: true,
            });
        }
        for &(rule_index, rule, kind) in &classified[layer_index].matches {
            let certain = kind == word_patterns::Match::Definite;
            let uncertain = kind == word_patterns::Match::Possible;
            if !certain && !uncertain {
                continue;
            }
            let (broad, regex_flags) = rule.preview_metadata();
            matches.push(bcode_agent_profile::PreviewCommandMatch {
                subject_index: preview_index(subject_index),
                layer_index: preview_index(layer_index),
                rule_index: preview_index(rule_index),
                rule_kind: "command_patterns".to_owned(),
                winning: locator == Some((layer_index, true, rule_index)),
                decision: agent_decision(rule.action),
                broad,
                regex_flags,
                uncertain,
            });
        }
    }
    matches
}

/// A preview locator index on the wire. Analysis limits keep subjects far below `u32::MAX`; an
/// index beyond it saturates rather than wrapping.
fn preview_index(index: usize) -> u32 {
    u32::try_from(index).unwrap_or(u32::MAX)
}

fn evaluate_base_subject(
    layer: &CompiledCommandLayer,
    subject: &shell_subject::Subject<'_>,
    restriction_only: bool,
    classified: &[word_patterns::ClassifiedWords<'_>],
) -> ShellSubjectDecision {
    let word_rules = &classified[0];
    let mut winning_locator = None;
    let mut winning: Option<(Action, Rule, &str)> = None;
    for candidate in &subject.candidates {
        let Some((index, rule)) = layer
            .legacy_candidates(candidate)
            .filter(|(_, rule)| applies_to_subject(rule, restriction_only))
            .filter(|(_, rule)| glob_matches(&rule.pattern, candidate))
            .max_by_key(|(_, rule)| (rule.specificity, rule.pattern.len()))
        else {
            continue;
        };
        let replace = winning.as_ref().is_none_or(|(_, current, _)| {
            (rule.specificity, rule.pattern.len()) > (current.specificity, current.pattern.len())
        });
        if replace {
            winning_locator = Some((0, false, index));
            winning = Some((rule.action, rule.clone(), candidate.as_ref()));
        }
    }
    let exact_legacy_deny = matches!(
        &winning,
        Some((Action::Deny, legacy_rule, _)) if !legacy_rule.pattern.contains('*')
    );
    let mut locator = winning_locator;
    let (mut action, mut rule, mut candidate) = winning.unwrap_or_else(|| {
        (
            if restriction_only {
                Action::Allow
            } else {
                Action::Deny
            },
            Rule {
                pattern: MISSING_RULE.to_owned(),
                action: if restriction_only {
                    Action::Allow
                } else {
                    Action::Deny
                },
                specificity: 0,
            },
            subject.source,
        )
    });
    if let Some(word_rule) = word_rules.matching() {
        // A structured rule can refine a legacy wildcard, but cannot
        // override an exact legacy denial.
        if !exact_legacy_deny {
            locator = Some((0, true, word_rule.index));
            action = word_rule.action;
            rule = Rule {
                pattern: word_rule.pattern.clone(),
                action,
                specificity: usize::MAX,
            };
            candidate = subject.source;
        }
    }
    if let Some(uncertain_deny) = word_rules.possible_restriction(Action::Deny) {
        locator = Some((0, true, uncertain_deny.index));
        action = Action::Deny;
        rule = Rule {
            pattern: uncertain_deny.pattern.clone(),
            action,
            specificity: usize::MAX,
        };
        candidate = subject.source;
    }
    if let Some(possible_ask) = word_rules.possible_restriction(Action::Ask)
        && action == Action::Allow
    {
        locator = Some((0, true, possible_ask.index));
        action = Action::Ask;
        rule = Rule {
            pattern: possible_ask.pattern.clone(),
            action,
            specificity: usize::MAX,
        };
        candidate = subject.source;
    }
    for (index, possible) in legacy_symbolic::restrictions(layer, subject) {
        if action_precedence(possible.action) > action_precedence(action) {
            locator = Some((0, false, index));
            action = possible.action;
            rule = possible.clone();
            candidate = subject.source;
        }
    }
    ShellSubjectDecision {
        action,
        rule,
        candidate: candidate.to_owned(),
        subject: subject.source.to_owned(),
        span: Some(subject.span),
        kind: ShellPolicySubjectKind::Command,
        locator,
        restriction_view: restriction_only,
        possible: false,
    }
}

fn evaluate_subject(
    compiled: &compiled_commands::CompiledCommandPolicy,
    subject: &shell_subject::Subject<'_>,
    restriction_only: bool,
    subject_index: usize,
) -> (
    ShellSubjectDecision,
    Vec<bcode_agent_profile::PreviewCommandMatch>,
) {
    let classified = compiled
        .layers
        .iter()
        .map(|layer| layer.words.classified(subject))
        .collect::<Vec<_>>();
    let result = if compiled.ordered {
        evaluate_ordered_subject(&compiled.layers, subject, restriction_only, &classified)
    } else {
        evaluate_base_subject(&compiled.layers[0], subject, restriction_only, &classified)
    };
    let matches = preview_command_matches(
        &compiled.layers,
        restriction_only,
        subject,
        subject_index,
        result.locator,
        &classified,
    );
    (result, matches)
}

#[allow(clippy::too_many_lines)]
fn evaluate_shell(
    config: &AgentConfig,
    own_tools: &BTreeMap<String, bool>,
    request: &EvaluateToolCallRequest,
    cwd: &Path,
) -> PolicyEvaluation {
    let ToolPolicyOperation::Command {
        command,
        working_directory,
        analysis,
        analysis_error,
    } = &request.operation
    else {
        return shell_fact_denied(request, "shell policy operation is not a command");
    };
    let exec_cwd = working_directory.as_deref().map_or_else(
        || cwd.to_path_buf(),
        |dir| {
            let path = Path::new(dir);
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                cwd.join(path)
            }
        },
    );
    let Some(command) = command.as_deref() else {
        return shell_fact_denied(request, "shell command is missing");
    };
    if let Some(error) = analysis_error {
        let message =
            if error.kind == bcode_shell_command_analysis_models::ShellAnalysisErrorKind::Syntax {
                format!(
                    "{}; fix the shell syntax (or avoid unquoted `)` inside `$(...)` by using \
                 standard input or `(pattern)` in `case`)",
                    error.message
                )
            } else {
                error.message.clone()
            };
        return shell_fact_unverifiable(request, &message);
    }
    let Some(analysis) = analysis.as_ref() else {
        return shell_fact_unverifiable(request, "structured shell analysis is missing");
    };
    let schema = bcode_shell_command_analysis_models::SHELL_ANALYSIS_SCHEMA_VERSION;
    if analysis.schema_version != schema {
        return shell_fact_unverifiable(
            request,
            &format!(
                "its analysis has version {}, and the policy reads version {schema}; Bcode and its \
                 plugins are from different builds, so update and restart them together",
                analysis.schema_version
            ),
        );
    }
    if analysis.source != command
        || analysis.dialect != bcode_shell_command_analysis_models::ShellDialect::Posix
    {
        return shell_fact_unverifiable(request, "its analysis is for another command");
    }

    let need_dynamic_targets = !analysis.completeness.is_complete()
        || analysis
            .redirections
            .iter()
            .any(|redirect| redirect.static_path.is_none());
    let initial_targets = if need_dynamic_targets {
        bcode_shell_command_analysis::inspect_dynamic_targets(
            &bcode_shell_command_analysis_models::ShellAnalysisRequest::posix(command),
        )
        .unwrap_or_default()
    } else {
        bcode_shell_command_analysis::DynamicTargetInfo::default()
    };

    let authorized_worktree = request.authorized_worktree.as_deref().map(Path::new);
    let (
        effective_analysis,
        effective_targets,
        extra_analyses,
        resolved_stdin_spans,
        inlined_source_commands,
        file_gap,
        read_restriction,
    ) = match shell_files::resolve_shell_files(
        analysis,
        &initial_targets,
        &config.permission.read,
        config.permission.external_directory,
        cwd,
        &exec_cwd,
        authorized_worktree,
    ) {
        shell_files::ResolvedShellFiles::Unchanged => (
            analysis.clone(),
            initial_targets,
            Vec::new(),
            BTreeSet::new(),
            Vec::new(),
            None,
            None,
        ),
        shell_files::ResolvedShellFiles::ReadRestricted {
            action,
            path,
            pattern,
        } => {
            // Keep the file unread and defer returning Ask until independently certain command
            // denials in the rest of the shell program have been checked (deny > ask).
            let gap_reason =
                format!("reading shell file '{path}' is restricted by rule '{pattern}'");
            (
                analysis.clone(),
                initial_targets,
                Vec::new(),
                BTreeSet::new(),
                Vec::new(),
                Some(gap_reason),
                Some((action, path, pattern)),
            )
        }
        shell_files::ResolvedShellFiles::Unverifiable(reason) => (
            analysis.clone(),
            initial_targets,
            Vec::new(),
            BTreeSet::new(),
            Vec::new(),
            Some(reason),
            None,
        ),
        shell_files::ResolvedShellFiles::Resolved {
            combined,
            combined_targets,
            extra_analyses,
            resolved_stdin_spans,
            inlined_source_commands,
        } => (
            combined,
            combined_targets,
            extra_analyses,
            resolved_stdin_spans,
            inlined_source_commands,
            None,
            None,
        ),
    };
    let analysis = &effective_analysis;

    // With a gap, nothing is allowed, and only a command that a rule certainly denies counts.
    let mut gap =
        file_gap.or_else(|| refusal::analysis_gap_ignoring(analysis, &resolved_stdin_spans));
    if let Some(gap) = &gap
        && (analysis.commands.is_empty() || !refusal::commands_are_certain(analysis))
    {
        if let Some((action, path, pattern)) = read_restriction {
            return read_restricted_evaluation(request, action, path, pattern);
        }
        return shell_fact_unverifiable(request, gap);
    }
    // A program that runs no command, such as `[[ -f file ]]`, is judged as a whole.
    let whole = [whole_program(analysis)];
    let commands = if analysis.commands.is_empty() {
        &whole[..]
    } else {
        &analysis.commands
    };

    let compiled = match compiled_commands::cached(config) {
        Ok(compiled) => compiled,
        Err(error) => {
            return shell_fact_denied(request, &format!("invalid command policy: {error}"));
        }
    };
    let mut results = Vec::new();
    let mut matches = Vec::new();
    let mut definite_deny = false;
    let mut denied_by_name = Vec::new();
    let writers_denied = file_writes::denied(own_tools);

    // Evaluate original `source`/`.` commands that were inlined so rules like `"source *" = "deny"`
    // still enforce against them.
    for source_cmd in &inlined_source_commands {
        let subject = shell_subject::Subject::original(source_cmd);
        let (result, subject_matches) = evaluate_subject(&compiled, &subject, false, 0);
        let certain = !result.possible
            && !subject_matches
                .iter()
                .any(|matched| matched.winning && matched.uncertain);
        definite_deny |= certain && result.action == Action::Deny;
        denied_by_name.push(is_denied_by_name(&result, certain));
        results.push(result);
    }

    let all_commands = commands
        .iter()
        .enumerate()
        .map(|(index, cmd)| (Some(index), cmd))
        .chain(
            extra_analyses
                .iter()
                .flat_map(|(extra, _, _)| extra.commands.iter().map(|cmd| (None, cmd))),
        );
    for (preview_slot, original) in all_commands {
        let subject_index = preview_slot.unwrap_or(usize::MAX);
        let subject = match environment::effective_command(original) {
            Ok(subject) => subject,
            Err(reason) => {
                gap.get_or_insert_with(|| reason.to_owned());
                continue;
            }
        };
        let subject = &subject;
        if !matches!(
            *subject.executable,
            bcode_shell_command_analysis_models::ShellWord::Static { .. }
        ) {
            gap.get_or_insert_with(|| {
                "which program runs is known only when it runs; write its name directly or assign \
                 it to a variable in the same command"
                    .to_owned()
            });
            continue;
        }
        if subject.candidates.is_empty() {
            gap.get_or_insert_with(|| "shell command has no policy match candidate".to_owned());
            continue;
        }
        let (mut result, mut subject_matches) =
            evaluate_subject(&compiled, subject, false, subject_index);
        let mut writes = file_writes::writes(subject);
        let mut named = writers_denied && names_writer(&compiled, subject, &subject_matches);
        if let Err(error) = execution_views::visit(subject, |view| {
            writes = writes.max(file_writes::writes(view));
            // Variables that cannot change the command do not bring back a restriction that a
            // later rule lifts from the same command without them.
            if view.without_inert_assignments
                && evaluate_subject(&compiled, view, false, subject_index)
                    .0
                    .action
                    == Action::Allow
            {
                return;
            }
            let (mut restriction, view_matches) =
                evaluate_subject(&compiled, view, true, subject_index);
            named |= writers_denied && names_writer(&compiled, view, &view_matches);
            let replaces = restriction.locator.is_some()
                && action_precedence(restriction.action) > action_precedence(result.action);
            if replaces {
                subject.source.clone_into(&mut restriction.subject);
                result = restriction;
                for matched in &mut subject_matches {
                    matched.winning = false;
                }
            }
            for mut matched in view_matches {
                matched.winning &= replaces;
                if matched.decision == AgentDecision::Allow {
                    continue;
                }
                // A rule that matches both the original and a view is listed once.
                let known = subject_matches.iter_mut().find(|known| {
                    **known
                        == bcode_agent_profile::PreviewCommandMatch {
                            winning: known.winning,
                            ..matched.clone()
                        }
                });
                match known {
                    Some(known) => known.winning |= matched.winning,
                    None => subject_matches.push(matched),
                }
            }
        }) {
            gap.get_or_insert(error);
        }
        if writers_denied && !named && writes != file_writes::Writes::No {
            definite_deny |= writes == file_writes::Writes::Yes;
            deny_file_writes(&mut result, &mut subject_matches, writes);
        }
        // A deny that holds only through a possible match (words that depend on runtime
        // values) is uncertain; any definite denial in the program keeps the whole one certain.
        let certain = !result.possible
            && !subject_matches
                .iter()
                .any(|matched| matched.winning && matched.uncertain);
        definite_deny |= certain && result.action == Action::Deny;
        denied_by_name.push(is_denied_by_name(&result, certain));
        if preview_slot.is_some() {
            matches.extend(subject_matches);
        }
        results.push(result);
    }

    let mut places = places_for_request(request, cwd);
    let all_redirections = analysis
        .redirections
        .iter()
        .map(|r| (r, &effective_targets, exec_cwd.as_path()))
        .chain(
            extra_analyses
                .iter()
                .flat_map(|(extra, targets, extra_cwd)| {
                    extra
                        .redirections
                        .iter()
                        .map(move |r| (r, targets, extra_cwd.as_path()))
                }),
        );
    for (redirect, redirect_targets, redirect_exec_cwd) in all_redirections {
        let (rules, fallback) = match redirect.kind {
            bcode_shell_command_analysis_models::ShellRedirectionKind::Input => {
                (&config.permission.read, Action::Allow)
            }
            bcode_shell_command_analysis_models::ShellRedirectionKind::OutputTruncate
            | bcode_shell_command_analysis_models::ShellRedirectionKind::OutputAppend
            | bcode_shell_command_analysis_models::ShellRedirectionKind::InputOutput => {
                (&config.permission.write, Action::Deny)
            }
            bcode_shell_command_analysis_models::ShellRedirectionKind::Duplicate => {
                if redirect.static_path.is_none() {
                    gap.get_or_insert_with(|| {
                        "the descriptor or file of a redirection is known only when it runs; \
                         write the descriptor number or path without variables or substitutions"
                            .to_owned()
                    });
                }
                continue;
            }
            bcode_shell_command_analysis_models::ShellRedirectionKind::Close
            | bcode_shell_command_analysis_models::ShellRedirectionKind::HereDocument
            | bcode_shell_command_analysis_models::ShellRedirectionKind::HereString => continue,
            _ => return shell_fact_denied(request, "unknown shell redirection kind"),
        };
        if let Some(path) = redirect.static_path.as_deref() {
            let resolved_path = if Path::new(path).is_absolute() || redirect_exec_cwd == cwd {
                path.to_owned()
            } else if let Ok(rel_dir) = redirect_exec_cwd.strip_prefix(cwd) {
                rel_dir.join(path).to_string_lossy().into_owned()
            } else {
                redirect_exec_cwd.join(path).to_string_lossy().into_owned()
            };
            let place = places.find(&resolved_path);
            let action = places
                .compile(rules)
                .judge(&mut places, &place)
                .iter()
                .filter_map(|judgement| judgement.action(fallback))
                .max_by_key(|action| action_precedence(*action))
                .unwrap_or(fallback);
            // A static redirection target is exact: its denial is definite.
            definite_deny |= action == Action::Deny;
            results.push(ShellSubjectDecision {
                action,
                rule: Rule {
                    pattern: format!("redirection:{path}"),
                    action,
                    specificity: usize::MAX,
                },
                candidate: path.to_owned(),
                subject: place.describe(),
                span: Some(redirect.span),
                kind: ShellPolicySubjectKind::Redirection,
                locator: None,
                restriction_view: false,
                possible: false,
            });
            continue;
        }
        // Dynamic target: check whether its exact path under `$HOME`/`$PWD` or its containing
        // folder is proven without path traversal.
        let folder_fact = redirect_targets
            .known_redirection_folders
            .iter()
            .find(|folder| folder.span == redirect.span);
        let resolved_folder = folder_fact
            .and_then(|folder| shell_files::resolve_redirection_folder(folder, redirect_exec_cwd));
        match resolved_folder {
            Some(shell_files::ResolvedRedirectionTarget::ExactPath(path)) => {
                let place = places.find(&path);
                let action = places
                    .compile(rules)
                    .judge(&mut places, &place)
                    .iter()
                    .filter_map(|judgement| judgement.action(fallback))
                    .max_by_key(|action| action_precedence(*action))
                    .unwrap_or(fallback);
                definite_deny |= action == Action::Deny;
                results.push(ShellSubjectDecision {
                    action,
                    rule: Rule {
                        pattern: format!("redirection:{path}"),
                        action,
                        specificity: usize::MAX,
                    },
                    candidate: path,
                    subject: place.describe(),
                    span: Some(redirect.span),
                    kind: ShellPolicySubjectKind::Redirection,
                    locator: None,
                    restriction_view: false,
                    possible: false,
                });
            }
            Some(shell_files::ResolvedRedirectionTarget::KnownFolder(dir)) => {
                let folder = folder_fact.expect("resolved folder came from folder_fact");
                let dir_place = places.find(&dir);
                let compiled_rules = places.compile(rules);
                if let Some((action, matched_rule)) = compiled_rules.judge_below(
                    &mut places,
                    &dir_place,
                    fallback,
                    &folder.leaf_prefix,
                    &folder.leaf_suffix,
                    folder.has_dynamic_subdir,
                    folder.fresh_mktemp_dir,
                    folder.prior_may_create_symlink,
                ) {
                    definite_deny |= action == Action::Deny;
                    let pattern = matched_rule.map_or_else(
                        || format!("redirection:{dir}/*"),
                        |pat| format!("redirection:{pat}"),
                    );
                    results.push(ShellSubjectDecision {
                        action,
                        rule: Rule {
                            pattern,
                            action,
                            specificity: usize::MAX,
                        },
                        candidate: dir,
                        subject: dir_place.describe(),
                        span: Some(redirect.span),
                        kind: ShellPolicySubjectKind::Redirection,
                        locator: None,
                        restriction_view: false,
                        possible: false,
                    });
                } else {
                    gap.get_or_insert_with(|| {
                        "the dynamic redirection target could match a symbolic link in that \
                         folder; write a fixed filename or redirect into a freshly created \
                         `mktemp -d` directory guarded by `&&`"
                            .to_owned()
                    });
                }
            }
            None => {
                gap.get_or_insert_with(|| {
                    "the file of a redirection is known only when it runs; write its path without \
                     variables or substitutions, assign the path to a variable in the same \
                     command, or redirect into a known folder with a fixed or numeric filename"
                        .to_owned()
                });
            }
        }
    }

    if let Some(gap) = gap {
        // The results of the commands come before those of the redirections.
        let mut named = denied_by_name.into_iter();
        results.retain(|_| named.next().unwrap_or(false));
        if results.is_empty() {
            if let Some((action, path, pattern)) = read_restriction {
                return read_restricted_evaluation(request, action, path, pattern);
            }
            return shell_fact_unverifiable(request, &gap);
        }
    }

    let winner = results
        .into_iter()
        .max_by_key(|result| action_precedence(result.action))
        .expect("shell analysis contains at least one command result");
    let decision = agent_decision(winner.action);
    let winner_index = analysis
        .commands
        .iter()
        .position(|command| Some(command.span) == winner.span && command.source == winner.subject)
        .map(preview_index);
    let possible = winner.possible
        || matches.iter().any(|matched| {
            Some(matched.subject_index) == winner_index && matched.winning && matched.uncertain
        });
    let certainty = if possible { "possible" } else { "definite" };
    let aggregate_reason = format!(
        "{} shell program: {} '{}' at bytes {}..{} using candidate '{}'{} matched rule '{}'{} ({:?}); configured action {:?}, {} match; aggregate precedence deny > ask > allow selected {:?}",
        match decision {
            AgentDecision::Allow => "allowed",
            AgentDecision::Ask => "asks before",
            AgentDecision::Deny => "denied",
        },
        match winner.kind {
            ShellPolicySubjectKind::Command => "command subject",
            ShellPolicySubjectKind::Redirection => "redirection",
        },
        winner.subject,
        winner.span.map_or(0, |span| span.start),
        winner.span.map_or(0, |span| span.end),
        winner.candidate,
        if winner.restriction_view {
            " (the command without prefix and path)"
        } else {
            ""
        },
        winner.rule.pattern,
        winner
            .locator
            .map_or_default(|(layer, ..)| format!(" of command policy layer {layer}")),
        analysis.dialect,
        agent_decision(winner.rule.action),
        certainty,
        decision,
    );
    let aggregate_reason = if winner.rule.pattern == file_writes::RULE {
        format!("{aggregate_reason}; {}", file_writes::HINT)
    } else if possible && decision != AgentDecision::Allow {
        format!(
            "{aggregate_reason}; some arguments are known only when it runs — write the \
             subcommand and options as fixed words, or put `--` before dynamic arguments"
        )
    } else {
        aggregate_reason
    };
    let remember_patterns = shell_remember_patterns(&winner, &analysis.commands);
    let diagnostic = ShellPolicyDiagnostic {
        original_source: analysis.source.clone(),
        subject: winner.subject.clone(),
        span: winner.span,
        dialect: analysis.dialect,
        match_candidate: winner.candidate,
        matched_rule: winner.rule.pattern.clone(),
        rule_action: Some(agent_decision(winner.rule.action)),
        match_certainty: Some(certainty.to_owned()),
        subject_kind: winner.kind,
        subject_decision: decision,
        aggregate_decision: decision,
        remember_patterns,
        aggregate_reason: aggregate_reason.clone(),
    };
    let mut result = shell_evaluation(
        decision,
        aggregate_reason,
        Some(winner.rule.pattern),
        Some(winner.subject),
        diagnostic,
    );
    result.response.uncertain = decision == AgentDecision::Deny && !definite_deny;
    result.matches = matches;
    result
}

/// The subject that stands for a program without commands.
fn whole_program(
    analysis: &bcode_shell_command_analysis_models::ShellAnalysis,
) -> bcode_shell_command_analysis_models::ShellCommand {
    use bcode_shell_command_analysis_models as shell;

    let source = analysis.source.trim().to_owned();
    let span =
        shell::ShellSourceSpan::new(0, u32::try_from(analysis.source.len()).unwrap_or(u32::MAX));
    shell::ShellCommand {
        id: shell::ShellCommandId(0),
        parent_id: None,
        relation: shell::ShellCommandRelation::Root,
        span,
        executable: shell::ShellWord::Static {
            // The command that does nothing.
            value: ":".to_owned(),
            span,
        },
        arguments: Vec::new(),
        assignments: Vec::new(),
        context: shell::ShellCommandContext::default(),
        match_candidates: vec![shell::ShellCommandMatchCandidate {
            subject: source.clone(),
            kind: shell::ShellCommandMatchCandidateKind::Original,
            transformation: None,
        }],
        source,
    }
}

/// Whether a rule that matches for certain and does not deny names the file-writing command that
/// `subject` is.
fn names_writer(
    compiled: &compiled_commands::CompiledCommandPolicy,
    subject: &shell_subject::Subject<'_>,
    matches: &[bcode_agent_profile::PreviewCommandMatch],
) -> bool {
    matches
        .iter()
        .filter(|matched| !matched.uncertain && matched.decision != AgentDecision::Deny)
        .filter_map(|matched| {
            let layer = compiled.layers.get(matched.layer_index as usize)?;
            let index = matched.rule_index as usize;
            if matched.rule_kind == "command" {
                layer.legacy.get(index).map(|rule| rule.pattern.as_str())
            } else {
                layer.words.get(index).map(|rule| rule.pattern.as_str())
            }
        })
        .any(|pattern| file_writes::is_named_by(subject, pattern))
}

/// Turn an allow or an ask for a file-writing command into a deny. A deny stays as it is.
fn deny_file_writes(
    result: &mut ShellSubjectDecision,
    matches: &mut [bcode_agent_profile::PreviewCommandMatch],
    writes: file_writes::Writes,
) {
    if result.action == Action::Deny {
        return;
    }
    result.action = Action::Deny;
    result.rule = Rule {
        pattern: file_writes::RULE.to_owned(),
        action: Action::Deny,
        specificity: usize::MAX,
    };
    result.candidate.clone_from(&result.subject);
    result.locator = None;
    result.restriction_view = false;
    result.possible = writes == file_writes::Writes::Possibly;
    for matched in matches {
        matched.winning = false;
    }
}

fn shell_remember_patterns(
    winner: &ShellSubjectDecision,
    commands: &[bcode_shell_command_analysis_models::ShellCommand],
) -> Vec<String> {
    if winner.kind != ShellPolicySubjectKind::Command {
        return Vec::new();
    }
    // Commands of nested scripts have spans of their own script, so a span alone is ambiguous.
    let Some(command) = commands
        .iter()
        .find(|command| Some(command.span) == winner.span && command.source == winner.subject)
    else {
        return Vec::new();
    };
    let bcode_shell_command_analysis_models::ShellWord::Static { value, .. } = &command.executable
    else {
        return Vec::new();
    };
    if !command.assignments.is_empty() || value.is_empty() {
        return Vec::new();
    }
    vec![command.source.clone(), format!("{value} *")]
}

const fn agent_decision(action: Action) -> AgentDecision {
    match action {
        Action::Allow => AgentDecision::Allow,
        Action::Ask => AgentDecision::Ask,
        Action::Deny => AgentDecision::Deny,
    }
}

const fn action_precedence(action: Action) -> u8 {
    match action {
        Action::Allow => 0,
        Action::Ask => 1,
        Action::Deny => 2,
    }
}

/// The command cannot be checked against the agent's rules (the analyzer cannot tell exactly
/// what it runs). It stays denied, marked uncertain: callers may ask instead, and permission
/// bypass may allow it.
fn shell_fact_unverifiable(request: &EvaluateToolCallRequest, reason: &str) -> PolicyEvaluation {
    let mut result = evaluation(
        AgentDecision::Deny,
        format!(
            "{} agent cannot check this shell command against its rules: {reason}",
            request.agent_id
        ),
        None,
        None,
    );
    result.response.uncertain = true;
    result
}

fn shell_fact_denied(request: &EvaluateToolCallRequest, reason: &str) -> PolicyEvaluation {
    evaluation(
        AgentDecision::Deny,
        format!("{} agent denied shell command: {reason}", request.agent_id),
        None,
        None,
    )
}

const fn shell_evaluation(
    decision: AgentDecision,
    reason: String,
    matched_rule: Option<String>,
    command_part: Option<String>,
    shell: ShellPolicyDiagnostic,
) -> PolicyEvaluation {
    PolicyEvaluation {
        response: EvaluateToolCallResponse {
            decision,
            reason: Some(reason),
            shell: Some(shell),
            uncertain: false,
            resources: Vec::new(),
            remember_options: Vec::new(),
            never_asks: false,
            would_ask: false,
            configuration_problem: None,
        },
        matched_rule,
        command_part,
        asks_for_tool: false,
        matches: Vec::new(),
    }
}

fn evaluation(
    decision: AgentDecision,
    reason: String,
    matched_rule: Option<String>,
    command_part: Option<String>,
) -> PolicyEvaluation {
    PolicyEvaluation {
        response: EvaluateToolCallResponse {
            decision,
            reason: (!reason.is_empty()).then_some(reason),
            shell: None,
            uncertain: false,
            resources: Vec::new(),
            remember_options: Vec::new(),
            never_asks: false,
            would_ask: false,
            configuration_problem: None,
        },
        matched_rule,
        command_part,
        asks_for_tool: false,
        matches: Vec::new(),
    }
}

fn external_path(
    config: &AgentConfig,
    request: &EvaluateToolCallRequest,
    cwd: &Path,
) -> Option<String> {
    if config.permission.external_directory == Action::Allow
        || matches!(
            request.operation,
            ToolPolicyOperation::ReadSessionArtifact { .. }
        )
    {
        return None;
    }
    let mut places = places_for_request(request, cwd);
    candidate_paths(request)
        .into_iter()
        .find(|path| places.find(path).is_outside())
}

fn places_for_request(request: &EvaluateToolCallRequest, cwd: &Path) -> Places {
    Places::with_authorized_worktree(cwd, request.authorized_worktree.as_deref().map(Path::new))
}

fn read_restricted_evaluation(
    request: &EvaluateToolCallRequest,
    action: Action,
    path: String,
    pattern: String,
) -> PolicyEvaluation {
    let decision = agent_decision(action);
    let reason = match action {
        Action::Deny => format!(
            "{} agent denied reading shell file '{path}' by rule '{pattern}'",
            request.agent_id
        ),
        Action::Ask => format!(
            "{} agent asks before reading shell file '{path}' (rule '{pattern}')",
            request.agent_id
        ),
        Action::Allow => String::new(),
    };
    evaluation(decision, reason, Some(pattern), Some(path))
}

/// Return candidate path resources produced by the tool owner.
///
/// Only read, search and write operations yield paths; compound and process operations yield none.
#[must_use]
pub fn candidate_paths(request: &EvaluateToolCallRequest) -> Vec<String> {
    match &request.operation {
        ToolPolicyOperation::Read { paths }
        | ToolPolicyOperation::ReadSessionArtifact { paths }
        | ToolPolicyOperation::Search { paths }
        | ToolPolicyOperation::Write { paths, .. } => paths.clone(),
        _ => Vec::new(),
    }
}

/// Return true when a path leads outside `cwd`, by its text or through symbolic links.
///
/// A path that is written with another name of `cwd` is outside, wherever it leads.
///
/// `cwd` must be absolute, or every path counts as inside.
#[must_use]
pub fn is_external_path(path: &str, cwd: &Path) -> bool {
    Places::new(cwd).find(path).is_outside()
}

/// The tools of Bcode that a native agent's own tools have as an alias.
const NATIVE_COUNTERPARTS: [&str; 6] = [
    "shell.run",
    "filesystem.read",
    "filesystem.write",
    "filesystem.edit",
    "web.fetch",
    "web.search",
];

/// Whether `request` is for a native agent's own tool, which names a tool of Bcode as an alias.
/// A tool of Bcode has its own name among its aliases too.
#[must_use]
pub fn is_native_tool(request: &EvaluateToolCallRequest) -> bool {
    let is_counterpart = |name: &String| NATIVE_COUNTERPARTS.contains(&name.as_str());
    !is_counterpart(&request.tool_name) && request.aliases.iter().any(is_counterpart)
}

/// Whether `request` is for a native tool whose name Bcode uses too, such as `edit`. That name is
/// only one of its aliases and does not decide before them.
#[must_use]
pub fn has_shared_name(request: &EvaluateToolCallRequest) -> bool {
    is_native_tool(request) && request.aliases.contains(&request.tool_name)
}

/// Whether the agent's tool map turns the tool on or off. Its own name decides before its
/// aliases, and among these `false` wins.
fn tool_enabled(config: &AgentConfig, request: &EvaluateToolCallRequest) -> Option<bool> {
    config.tools.get(&request.tool_name).copied().or_else(|| {
        request
            .aliases
            .iter()
            .filter_map(|alias| config.tools.get(alias).copied())
            .min()
    })
}

/// Compile command glob rules.
///
/// Only `permission.command` is compiled, not `command_patterns` or `command_policy`.
#[must_use]
pub fn compile_rules(config: &AgentConfig) -> Vec<Rule> {
    config
        .permission
        .command
        .iter()
        .map(|(pattern, action)| Rule {
            pattern: pattern.clone(),
            action: *action,
            specificity: rule_specificity(pattern),
        })
        .collect()
}

/// Return the most specific matching rule for a command.
#[must_use]
pub fn matching_rule(command: &str, rules: &[Rule]) -> Option<Rule> {
    rules
        .iter()
        .filter(|rule| glob_matches(&rule.pattern, command))
        .max_by_key(|rule| (rule.specificity, rule.pattern.len()))
        .cloned()
}

/// Match a Pi/OpenCode-style glob against a whole value.
///
/// Only `*` is special: it stands for any text, including none, spaces and newlines. The match
/// is exact: it succeeds if and only if some choice of text for every `*` turns the pattern into
/// the value, so `a*b` matches `abxb`. A pattern without `*` matches only itself.
///
/// The work is linear in the length of the pattern plus the length of the value, for any number
/// of `*`.
#[must_use]
pub fn glob_matches(pattern: &str, value: &str) -> bool {
    let Some((prefix, rest)) = pattern.split_once('*') else {
        return pattern == value;
    };
    let (middle, suffix) = rest.rsplit_once('*').unwrap_or(("", rest));
    // The ends are fixed, so only the parts between two stars have a choice of position. Taking
    // the first occurrence of each leaves the most text for those after it, so it finds a match
    // whenever there is one.
    let Some(mut remainder) = value
        .strip_prefix(prefix)
        .and_then(|value| value.strip_suffix(suffix))
    else {
        return false;
    };
    for part in middle.split('*') {
        let Some(index) = remainder.find(part) else {
            return false;
        };
        remainder = &remainder[index + part.len()..];
    }
    true
}

/// Return Pi/OpenCode-style rule specificity.
///
/// This is the number of characters other than `*`, plus 1000 for a pattern without `*`.
#[must_use]
pub fn rule_specificity(pattern: &str) -> usize {
    let exact_bonus = if pattern.contains('*') { 0 } else { 1_000 };
    exact_bonus + pattern.chars().filter(|char| *char != '*').count()
}

/// Compiled glob rule for filesystem paths or web URLs.
#[derive(Debug, Clone)]
pub struct PathRule {
    pub pattern: String,
    pub action: Action,
    /// Rank given by [`path_rule_specificity`]; higher ranks are tried first.
    pub specificity: usize,
    matcher: globset::GlobMatcher,
}

impl PartialEq for PathRule {
    fn eq(&self, other: &Self) -> bool {
        self.pattern == other.pattern
            && self.action == other.action
            && self.specificity == other.specificity
    }
}

impl Eq for PathRule {}

/// Compile a map of path glob patterns into matchable rules.
///
/// Invalid glob patterns are silently skipped so a single malformed entry
/// cannot disable the rest of an agent's policy.
///
/// `*` also matches `/`. Rules are ordered by descending specificity, then descending
/// pattern length, then pattern.
#[must_use]
pub fn compile_path_rules(rules: &BTreeMap<String, Action>) -> Vec<PathRule> {
    let mut compiled: Vec<PathRule> = rules
        .iter()
        .filter_map(|(pattern, action)| {
            let glob = globset::GlobBuilder::new(pattern)
                .literal_separator(false)
                .build()
                .ok()?;
            Some(PathRule {
                pattern: pattern.clone(),
                action: *action,
                specificity: path_rule_specificity(pattern),
                matcher: glob.compile_matcher(),
            })
        })
        .collect();
    compiled.sort_by(|lhs, rhs| {
        rhs.specificity
            .cmp(&lhs.specificity)
            .then_with(|| rhs.pattern.len().cmp(&lhs.pattern.len()))
            .then_with(|| lhs.pattern.cmp(&rhs.pattern))
    });
    compiled
}

/// Return the highest-specificity compiled path rule matching `path`.
///
/// `rules` must keep the order given by [`compile_path_rules`]. `path` is matched as written,
/// without normalization.
#[must_use]
pub fn matching_path_rule<'a>(rules: &'a [PathRule], path: &str) -> Option<&'a PathRule> {
    rules.iter().find(|rule| rule.matcher.is_match(path))
}

/// Return path-rule specificity.
///
/// Scores each pattern by the count of literal characters. Patterns without
/// glob metacharacters receive a large exact-match bonus so a literal path
/// always outranks a wildcard pattern of equivalent length.
#[must_use]
pub fn path_rule_specificity(pattern: &str) -> usize {
    let has_meta = pattern
        .chars()
        .any(|char| matches!(char, '*' | '?' | '[' | ']' | '{' | '}'));
    let literal_count = pattern
        .chars()
        .filter(|char| !matches!(char, '*' | '?' | '[' | ']' | '{' | '}'))
        .count();
    if has_meta {
        literal_count
    } else {
        1_000 + literal_count
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_agent_profile::{EvaluateToolCallRequest, ToolPolicyOperation};

    fn readable(
        rules: &[(&str, Action)],
        external_directory: Action,
        named: &str,
        paths: &[&str],
    ) -> Vec<bool> {
        let read = ToolPolicyOperation::Read {
            paths: vec![named.to_owned()],
        };
        let compound = ToolPolicyOperation::Compound {
            operations: vec![ToolPolicyOperation::ReadOnly, read.clone()],
        };
        let [alone, part] = [read, compound]
            .map(|operation| readable_by(rules, external_directory, operation, paths));
        assert_eq!(alone, part, "a compound names the paths of its parts");
        alone
    }

    fn readable_by(
        read: &[(&str, Action)],
        external_directory: Action,
        operation: ToolPolicyOperation,
        paths: &[&str],
    ) -> Vec<bool> {
        let config = AgentConfig {
            permission: PermissionConfig {
                read: read
                    .iter()
                    .map(|(pattern, action)| ((*pattern).to_owned(), *action))
                    .collect(),
                external_directory,
                ..PermissionConfig::default()
            },
            ..AgentConfig::default()
        };
        let request = EvaluateToolCallRequest {
            client_profile: None,
            claimed: false,
            session_id: bcode_session_models::SessionId::new(),
            agent_id: "build".to_owned(),
            tool_name: "example.search".to_owned(),
            operation,
            aliases: Vec::new(),
            requires_permission: false,
            policy_profile: None,
            cwd: None,
            authorized_worktree: None,
            effective_config_toml: None,
        };
        let paths = paths
            .iter()
            .map(|path| (*path).to_owned())
            .collect::<Vec<_>>();
        readable_paths(&config, &request, Path::new("/work"), &paths)
    }

    #[test]
    fn a_found_path_is_readable_only_when_its_own_rule_allows_it() {
        let rules = [
            ("**", Action::Allow),
            ("**/.env", Action::Deny),
            ("**/*.key", Action::Ask),
            ("/work/secret/**", Action::Deny),
            ("/work/secret/public.txt", Action::Allow),
        ];
        assert_eq!(
            readable(
                &rules,
                Action::Deny,
                "/work",
                &[
                    "/work/a.rs",
                    "/work/.env",
                    "/work/a.key",
                    "/work/secret/a",
                    "/work/secret/public.txt",
                    "/other/a.rs",
                ],
            ),
            [true, false, false, false, true, false]
        );
        // Another spelling of a path is no way around its rule.
        assert_eq!(
            readable(
                &rules,
                Action::Deny,
                "/work/.",
                &["/work/./secret/a", "/work/src/../secret/a", "/work/./a.rs"],
            ),
            [false, false, true]
        );
        // The directory itself is not what `secret/**` matches, its files are.
        assert_eq!(
            readable(&rules, Action::Deny, "/work/secret", &["/work/secret/a"]),
            [false]
        );
    }

    #[test]
    fn an_answered_question_covers_what_is_below_the_named_directory() {
        let rules = [
            ("**", Action::Ask),
            ("**/*.key", Action::Ask),
            ("**/.env", Action::Deny),
        ];
        let paths = [
            "/work/src/a.rs",
            "/work/src/a.key",
            "/work/src/.env",
            "/work/b.rs",
        ];
        // The call ran, so `**` was answered with yes for `src`. `*.key` is another question.
        assert_eq!(
            readable(&rules, Action::Allow, "/work/src", &paths),
            [true, false, false, false]
        );
        // The same holds for a directory outside the workspace.
        assert_eq!(
            readable(
                &[("**/*.key", Action::Ask)],
                Action::Ask,
                "/other/src",
                &["/other/src/a.rs", "/other/src/a.key", "/other/b.rs"],
            ),
            [true, false, false]
        );
    }

    #[test]
    fn a_disabled_tool_reads_nothing() {
        let config = AgentConfig {
            tools: BTreeMap::from([("example.search".to_owned(), false)]),
            ..AgentConfig::default()
        };
        let request = EvaluateToolCallRequest {
            client_profile: None,
            claimed: false,
            session_id: bcode_session_models::SessionId::new(),
            agent_id: "build".to_owned(),
            tool_name: "example.search".to_owned(),
            operation: ToolPolicyOperation::Read { paths: Vec::new() },
            aliases: Vec::new(),
            requires_permission: false,
            policy_profile: None,
            cwd: None,
            authorized_worktree: None,
            effective_config_toml: None,
        };
        let paths = ["/work/a".to_owned()];
        assert_eq!(
            readable_paths(&config, &request, Path::new("/work"), &paths),
            [false]
        );
    }

    /// Every way in which a path rule meets a path: the tools that read, write and edit, and the
    /// redirections of a shell command. `rules` apply to all of them.
    fn path_decisions(
        cwd: &Path,
        rules: &[(&str, Action)],
        external_directory: Action,
        path: &str,
    ) -> [AgentDecision; 5] {
        let rules = rules
            .iter()
            .map(|(pattern, action)| ((*pattern).to_owned(), *action))
            .collect::<BTreeMap<_, _>>();
        let config = AgentConfig {
            permission: PermissionConfig {
                command: BTreeMap::from([("*".to_owned(), Action::Allow)]),
                read: rules.clone(),
                write: rules.clone(),
                edit: rules,
                external_directory,
                ..PermissionConfig::default()
            },
            ..AgentConfig::default()
        };
        [
            path_request("filesystem.read", path),
            path_request("filesystem.write", path),
            path_request("filesystem.edit", path),
            request("build", &format!("cat < '{path}'")),
            request("build", &format!("echo > '{path}'")),
        ]
        .map(|request| evaluate_tool_call(&config, &request, cwd).response.decision)
    }

    #[test]
    fn a_path_rule_holds_for_every_spelling_of_a_place() {
        let rules = [
            ("**", Action::Allow),
            ("/work/secret/**", Action::Deny),
            ("/work/open/**", Action::Allow),
        ];
        let decide = |path: &str| path_decisions(Path::new("/work"), &rules, Action::Allow, path);
        for path in [
            "/work/secret/keys",
            "/work/./secret/keys",
            "/work//secret///keys",
            "/work/src/../secret/keys",
            "/work/open/../secret/keys",
            "/../work/secret/./keys",
            "secret/keys",
            "./secret/keys",
            "../work/secret/keys",
        ] {
            assert_eq!(decide(path), [AgentDecision::Deny; 5], "{path}");
        }
        for path in [
            "/work/./secretary/keys",
            "/work/a..b/secret",
            "secret/../a",
            "./a",
            "../a",
        ] {
            assert_eq!(decide(path), [AgentDecision::Allow; 5], "{path}");
        }
        // The text matches the rule, though the place does not.
        assert_eq!(decide("/work/secret/../a"), [AgentDecision::Deny; 5]);
        // A rule may itself be spelled another way.
        for pattern in [
            "/work/./x/../secret/*",
            "/work/./secret/**",
            "/work//secret/*",
        ] {
            let rules = [("**", Action::Allow), (pattern, Action::Deny)];
            for (path, expected) in [
                ("/work/secret/keys", AgentDecision::Deny),
                ("/work/x/secret/keys", AgentDecision::Allow),
            ] {
                assert_eq!(
                    path_decisions(Path::new("/work"), &rules, Action::Allow, path),
                    [expected; 5],
                    "{pattern} {path}"
                );
            }
        }
    }

    #[test]
    fn an_empty_alternative_covers_a_directory_with_what_is_below_it() {
        let rules = [("**", Action::Allow), ("/work/secret{,/**}", Action::Deny)];
        for (path, expected) in [
            ("/work/secret", AgentDecision::Deny),
            ("/work/secret/a", AgentDecision::Deny),
            ("/work/secretary", AgentDecision::Allow),
        ] {
            assert_eq!(
                path_decisions(Path::new("/work"), &rules, Action::Allow, path),
                [expected; 5],
                "{path}"
            );
        }
    }

    #[test]
    fn a_relative_rule_matches_relative_paths_only() {
        let decide = |pattern: &str, path: &str| {
            let rules = [("**", Action::Deny), (pattern, Action::Allow)];
            path_decisions(Path::new("/work"), &rules, Action::Allow, path)
        };
        for (pattern, path) in [
            ("target/**", "target/a"),
            ("./target/**", "./target/a"),
            ("../out/**", "../out/a"),
        ] {
            assert_eq!(decide(pattern, path), [AgentDecision::Allow; 5], "{path}");
        }
        for (pattern, path) in [
            ("target/**", "target/../a"),
            ("target/**", "/work/target/a"),
            // What the text of a path does not allow, the place does not either.
            ("target/**", "./target//a"),
            ("target/**", "x/../target/a"),
            ("../out/**", "../out/../a"),
        ] {
            assert_eq!(decide(pattern, path), [AgentDecision::Deny; 5], "{path}");
        }
    }

    /// A workspace `work` next to `other`, and the text of paths in the directory of both.
    #[cfg(unix)]
    struct Linked {
        _directory: tempfile::TempDir,
        root: std::path::PathBuf,
    }

    #[cfg(unix)]
    impl Linked {
        fn new(links: &[(&str, &str)]) -> Self {
            let directory = tempfile::tempdir().expect("directory");
            let root = directory.path().canonicalize().expect("path");
            for path in ["work/secret", "work/src", "other/deep"] {
                std::fs::create_dir_all(root.join(path)).expect("directory");
            }
            for (link, target) in links {
                std::os::unix::fs::symlink(target, root.join(link)).expect("link");
            }
            Self {
                _directory: directory,
                root,
            }
        }

        fn at(&self, path: &str) -> String {
            self.root.join(path).display().to_string()
        }

        fn decide(
            &self,
            cwd: &str,
            rules: &[(&str, Action)],
            external_directory: Action,
            path: &str,
        ) -> [AgentDecision; 5] {
            path_decisions(&self.root.join(cwd), rules, external_directory, path)
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_rule_holds_for_a_place_that_a_link_leads_to() {
        let linked = Linked::new(&[
            ("work/link", "secret"),
            ("work/src/key", "../secret/key"),
            ("work/chain", "link"),
            ("work/open", "src"),
            ("work/away", "../other/deep"),
        ]);
        let secret = linked.at("work/secret/**");
        // The exact name of the link is more specific, but says nothing about its target.
        let (key, link) = (linked.at("work/src/key"), linked.at("work/link/**"));
        for action in [Action::Deny, Action::Ask] {
            let rules = [
                ("**", Action::Allow),
                (secret.as_str(), action),
                (key.as_str(), Action::Allow),
                (link.as_str(), Action::Allow),
            ];
            let decide = |path: &str| linked.decide("work", &rules, Action::Allow, path);
            let expected = agent_decision(action);
            for path in ["link/key", "src/key", "chain/new/file", "open/key"] {
                assert_eq!(decide(path), [expected; 5], "{path}");
                assert_eq!(
                    decide(&linked.at(&format!("work/{path}"))),
                    [expected; 5],
                    "{path}"
                );
            }
            // `..` after a link starts from its target.
            assert_eq!(decide("away/../../work/secret/key"), [expected; 5]);
            for path in ["open/a", "away/a", "away/../a", "link/../a", "link"] {
                assert_eq!(decide(path), [AgentDecision::Allow; 5], "{path}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_target_without_a_rule_is_judged_by_the_name_of_the_link() {
        let linked = Linked::new(&[("work/away", "../other")]);
        let work = linked.at("work/**");
        let allowed = [(work.as_str(), Action::Allow)];
        let away = linked.at("work/away/a");
        assert_eq!(
            linked.decide("work", &allowed, Action::Allow, &away),
            [AgentDecision::Allow; 5]
        );
        // The rules for everything else apply to what is elsewhere.
        for action in [Action::Ask, Action::Deny] {
            let rules = [("**", action), (work.as_str(), Action::Allow)];
            assert_eq!(
                linked.decide("work", &rules, Action::Allow, &away),
                [agent_decision(action); 5]
            );
            assert_eq!(
                linked.decide("work", &rules, Action::Allow, &linked.at("work/src/a")),
                [AgentDecision::Allow; 5]
            );
            let [read, write, edit, ..] = linked.decide("work", &allowed, action, &away);
            assert_eq!([read, write, edit], [agent_decision(action); 3]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_rule_may_name_a_place_through_a_link() {
        let linked = Linked::new(&[
            ("home", "other"),
            ("alias", "work"),
            ("work/vault", "../other/deep"),
        ]);
        let expect = |cwd: &str, rules: &[(&str, Action)], path: &str, expected| {
            let decisions = linked.decide(cwd, rules, Action::Allow, &linked.at(path));
            assert_eq!(decisions, [expected; 5], "{cwd} {rules:?} {path}");
        };
        let secret = linked.at("alias/secret{,/**}");
        let denied = [("**", Action::Allow), (secret.as_str(), Action::Deny)];
        let real = linked.at("work/secret/**");
        let denied_real = [("**", Action::Allow), (real.as_str(), Action::Deny)];
        let alias = linked.at("alias/**");
        let allowed = [("**", Action::Deny), (alias.as_str(), Action::Allow)];
        for cwd in ["work", "alias"] {
            for root in ["work", "alias"] {
                let path = |name: &str| format!("{root}/{name}");
                expect(cwd, &denied, &path("secret/a"), AgentDecision::Deny);
                expect(cwd, &denied, &path("secret"), AgentDecision::Deny);
                expect(cwd, &denied, &path("src/a"), AgentDecision::Allow);
                expect(cwd, &denied_real, &path("secret/a"), AgentDecision::Deny);
            }
            expect(cwd, &allowed, "alias/src/a", AgentDecision::Allow);
            // The rule allows the name that it has.
            expect(cwd, &allowed, "work/src/a", AgentDecision::Deny);
        }
        let home = linked.at("home/**");
        let rules = [("**", Action::Ask), (home.as_str(), Action::Allow)];
        expect("work", &rules, "home/a", AgentDecision::Allow);
        expect("work", &rules, "other/a", AgentDecision::Ask);
        // What a rule allows in the workspace does not extend to where a link there leads,
        // whichever way the rule and the working directory name it.
        for root in ["work", "alias"] {
            let vault = linked.at(&format!("{root}/vault/**"));
            let rules = [("**", Action::Ask), (vault.as_str(), Action::Allow)];
            for cwd in ["work", "alias"] {
                for path in ["work/vault/a", "alias/vault/a", "other/deep/a"] {
                    expect(cwd, &rules, path, AgentDecision::Ask);
                }
            }
        }
        for pattern in ["vault/**", "./src/../vault/**"] {
            let rules = [("**", Action::Ask), (pattern, Action::Allow)];
            for cwd in ["work", "alias"] {
                let decisions = linked.decide(cwd, &rules, Action::Allow, "vault/a");
                assert_eq!(decisions, [AgentDecision::Ask; 5], "{pattern}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_question_about_an_outside_place_does_not_mask_a_denial() {
        let linked = Linked::new(&[("work/secret/away", "../../other")]);
        let by_name = linked.at("work/secret/**");
        let by_place = linked.at("other/deep/**");
        let rules = [
            (by_name.as_str(), Action::Deny),
            (by_place.as_str(), Action::Deny),
        ];
        for (path, expected) in [
            ("work/secret/away/a", AgentDecision::Deny),
            ("other/deep/a", AgentDecision::Deny),
            ("other/a", AgentDecision::Ask),
        ] {
            let request = path_request("filesystem.read", &linked.at(path));
            let config = AgentConfig {
                permission: PermissionConfig {
                    read: rules
                        .iter()
                        .map(|(pattern, action)| ((*pattern).to_owned(), *action))
                        .collect(),
                    external_directory: Action::Ask,
                    ..PermissionConfig::default()
                },
                ..AgentConfig::default()
            };
            let result = evaluate_tool_call(&config, &request, &linked.root.join("work"));
            assert_eq!(result.response.decision, expected, "{path}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_refusal_names_where_a_link_leads() {
        let linked = Linked::new(&[("work/link", "secret"), ("work/away", "../other")]);
        let secret = linked.at("work/secret/**");
        let config = AgentConfig {
            permission: PermissionConfig {
                read: BTreeMap::from([(secret, Action::Deny)]),
                external_directory: Action::Deny,
                ..PermissionConfig::default()
            },
            ..AgentConfig::default()
        };
        for (path, place) in [("link/key", "work/secret/key"), ("away/a", "other/a")] {
            let request = path_request("filesystem.read", path);
            let result = evaluate_tool_call(&config, &request, &linked.root.join("work"));
            let reason = result.response.reason.expect("reason");
            assert!(reason.contains(path), "{reason}");
            assert!(reason.contains(&linked.at(place)), "{reason}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn rules_rank_by_the_place_that_they_name() {
        let linked = Linked::new(&[("projects-of-mine", "other")]);
        let by_link = |rest: &str| linked.at(&format!("projects-of-mine/{rest}"));
        let by_place = |rest: &str| linked.at(&format!("other/{rest}"));
        let decide = |general: &str, special: &str, special_action, path: &str| {
            let general_action = match special_action {
                Action::Allow => Action::Deny,
                _ => Action::Allow,
            };
            let rules = [
                ("**", general_action),
                (general, general_action),
                (special, special_action),
            ];
            linked.decide("work", &rules, Action::Allow, path)
        };
        // However long the name of the link is, `deep` is the more specific place.
        for action in [Action::Ask, Action::Deny] {
            for (general, special) in [
                (by_link("**"), by_place("deep/**")),
                (by_place("**"), by_link("deep/**")),
            ] {
                for path in [by_link("deep/a"), by_place("deep/a")] {
                    assert_eq!(
                        decide(&general, &special, action, &path),
                        [agent_decision(action); 5],
                        "{general} {special} {path}"
                    );
                }
            }
        }
        // An exception within what is denied holds for the name that it uses.
        let (general, special) = (by_place("**"), by_link("deep/**"));
        assert_eq!(
            decide(&general, &special, Action::Allow, &by_link("deep/a")),
            [AgentDecision::Allow; 5]
        );
        assert_eq!(
            decide(&general, &special, Action::Allow, &by_link("a")),
            [AgentDecision::Deny; 5]
        );
    }

    #[test]
    fn a_relative_rule_ranks_as_the_place_that_it_names() {
        let cwd = Path::new("/home/user/a/long/name/of/a/workspace");
        let all = format!("{}/**", cwd.display());
        for action in [Action::Ask, Action::Deny] {
            for (pattern, path) in [
                (".env*", ".env.local"),
                (".env*", "./.env.local"),
                ("secret/**", "src/../secret/a"),
                ("*.key", "src/a.key"),
                ("**/secret/*", "src/secret/a"),
            ] {
                let rules = [
                    ("**", Action::Allow),
                    (all.as_str(), Action::Allow),
                    (pattern, action),
                ];
                assert_eq!(
                    path_decisions(cwd, &rules, Action::Allow, path),
                    [agent_decision(action); 5],
                    "{pattern} {path}"
                );
            }
            // Below a rule for everything, a more specific one still allows.
            let rules = [("**", action), ("target/**", Action::Allow)];
            assert_eq!(
                path_decisions(cwd, &rules, Action::Allow, "target/a"),
                [AgentDecision::Allow; 5]
            );
        }
    }

    #[test]
    fn of_equally_specific_rules_the_longer_decides_about_plain_paths() {
        let actions = [Action::Allow, Action::Ask, Action::Deny];
        for (shorter, longer, paths) in [
            ("*", "**", &["a", "src/a.rs", "/work/src/a.rs"][..]),
            ("/work/*", "/work/**", &["/work/a", "/work/src/a.rs"]),
            ("src/*", "src/**", &["src/a.rs", "src/deep/a.rs"]),
            ("*.rs", "**.rs", &["a.rs", "src/a.rs", "/work/src/a.rs"]),
        ] {
            for (first, second) in actions
                .iter()
                .flat_map(|first| actions.map(|second| (*first, second)))
            {
                let rules = [(shorter, first), (longer, second)];
                for path in paths {
                    assert_eq!(
                        path_decisions(Path::new("/work"), &rules, Action::Allow, path),
                        [agent_decision(second); 5],
                        "{rules:?} {path}"
                    );
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_question_names_where_a_link_leads_whatever_asks() {
        let linked = Linked::new(&[("work/link", "secret"), ("work/away", "../other")]);
        let cwd = linked.root.join("work");
        let secret = linked.at("work/secret/**");
        let away = linked.at("work/away/**");
        for (rules, external) in [
            // The name and the target ask.
            (&[("**", Action::Ask)][..], Action::Allow),
            (
                &[("away/**", Action::Ask), (&away, Action::Ask)],
                Action::Allow,
            ),
            // Nothing but the fallback for writes asks.
            (&[], Action::Allow),
            (&[], Action::Ask),
            (
                &[("**", Action::Ask), (&secret, Action::Allow)],
                Action::Allow,
            ),
        ] {
            let rules = rules
                .iter()
                .map(|(pattern, action)| ((*pattern).to_owned(), *action))
                .collect::<BTreeMap<_, _>>();
            let config = AgentConfig {
                permission: PermissionConfig {
                    command: BTreeMap::from([("*".to_owned(), Action::Allow)]),
                    write: rules,
                    external_directory: external,
                    ..PermissionConfig::default()
                },
                ..AgentConfig::default()
            };
            for (path, target) in [("away/a", "other/a"), ("link/a", "work/secret/a")] {
                for request in [
                    path_request("filesystem.write", path),
                    request("build", &format!("echo x > {path}")),
                ] {
                    let response = evaluate_tool_call(&config, &request, &cwd).response;
                    if response.decision == AgentDecision::Allow {
                        continue;
                    }
                    let reason = response.reason.expect("reason");
                    assert!(reason.contains(&linked.at(target)), "{external:?} {reason}");
                }
            }
            let request = path_request("filesystem.write", "src/a");
            let reason = evaluate_tool_call(&config, &request, &cwd).response.reason;
            assert!(!reason.unwrap_or_default().contains("leads to"));
        }
    }

    #[test]
    fn a_place_is_known_without_a_working_directory() {
        let process = std::env::current_dir().expect("directory");
        let here = format!("{}/**", process.display());
        for cwd in ["", "."] {
            let decide = |rules: &[(&str, Action)], path: &str| {
                path_decisions(Path::new(cwd), rules, Action::Deny, path)
            };
            // No relative rule covers every absolute path.
            let rules = [("**", Action::Deny), ("/tmp/**", Action::Allow)];
            assert_eq!(decide(&rules, "/tmp/a"), [AgentDecision::Allow; 5]);
            assert_eq!(decide(&rules, "/etc/a"), [AgentDecision::Deny; 5]);
            let rules = [("**", Action::Allow), (".", Action::Deny)];
            assert_eq!(decide(&rules, "/tmp/a"), [AgentDecision::Allow; 5]);
            let rules = [("**", Action::Allow), (here.as_str(), Action::Deny)];
            assert_eq!(decide(&rules, "a"), [AgentDecision::Deny; 5]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_rule_that_restricts_holds_for_other_names_of_the_same_file() {
        let linked = Linked::new(&[]);
        std::fs::write(linked.root.join("work/secret/key"), "").expect("file");
        std::fs::hard_link(
            linked.root.join("work/secret/key"),
            linked.root.join("work/src/copy"),
        )
        .expect("link");
        let key = linked.at("work/secret/key");
        for action in [Action::Ask, Action::Deny] {
            let rules = [("**", Action::Allow), (key.as_str(), action)];
            let decide = |path: &str| linked.decide("work", &rules, Action::Allow, path);
            assert_eq!(decide("src/copy"), [agent_decision(action); 5]);
            assert_eq!(decide("src/other"), [AgentDecision::Allow; 5]);
        }
        // An allow holds only for the names that it gives.
        let rules = [("**", Action::Deny), (key.as_str(), Action::Allow)];
        assert_eq!(
            linked.decide("work", &rules, Action::Allow, &linked.at("work/src/copy")),
            [AgentDecision::Deny; 5]
        );
        // Other names of a directory exist where the file system ignores case.
        if linked.root.join("work/SECRET").exists() {
            let secret = linked.at("work/secret/**");
            let rules = [("**", Action::Allow), (secret.as_str(), Action::Deny)];
            for path in ["SECRET/key", "SECRET/new/file"] {
                assert_eq!(
                    linked.decide("work", &rules, Action::Allow, path),
                    [AgentDecision::Deny; 5]
                );
            }
        }
    }

    /// The meaning of path rules before they knew places: the text of the path alone, matched by
    /// the most specific pattern. Written apart from the code that it is compared with.
    #[cfg(unix)]
    struct TextRule {
        action: Action,
        rank: (bool, usize, usize, std::cmp::Reverse<String>),
        matcher: globset::GlobMatcher,
    }

    #[cfg(unix)]
    impl TextRule {
        fn new((pattern, action): (&str, Action)) -> Self {
            let special = "*?[]{}";
            let written = pattern
                .chars()
                .filter(|character| !special.contains(*character))
                .count();
            Self {
                action,
                rank: (
                    written == pattern.chars().count(),
                    written,
                    pattern.len(),
                    std::cmp::Reverse(pattern.to_owned()),
                ),
                matcher: globset::Glob::new(pattern).expect("glob").compile_matcher(),
            }
        }

        fn decide(rules: &[&Self], fallback: Action, path: &str) -> AgentDecision {
            let rule = rules
                .iter()
                .filter(|rule| rule.matcher.is_match(path))
                .max_by_key(|rule| &rule.rank);
            agent_decision(rule.map_or(fallback, |rule| rule.action))
        }
    }

    /// A name, rules, and the paths to judge by them.
    #[cfg(unix)]
    type Case<'a> = (&'a str, &'a [(&'a str, Action)], &'a [&'a str]);

    #[cfg(unix)]
    #[test]
    fn places_change_what_the_text_of_a_path_decides_only_as_listed() {
        use Action::{Allow, Ask, Deny};
        let linked = Linked::new(&[
            ("current", "other"),
            ("alias", "work"),
            ("work/out", "../other"),
            ("work/link", "secret"),
        ]);
        let cases: &[Case<'_>] = &[
            (
                "another spelling",
                &[("**", Allow), ("@/work/secret/**", Deny)],
                &[
                    "@/work/secret/a",
                    "@/work/./secret/a",
                    "@/work//secret/a",
                    "@/work/src/../secret/a",
                    "@/work/secret/../a",
                    "secret/a",
                    "link/a",
                    "@/alias/secret/a",
                    "src/a",
                ],
            ),
            (
                "a rule through a link",
                &[("@/current/**", Allow), ("@/other/deep/**", Deny)],
                &[
                    "@/current/deep/a",
                    "@/current/a",
                    "@/other/deep/a",
                    "out/deep/a",
                ],
            ),
            (
                "an exception through a link",
                &[("@/other/**", Deny), ("@/current/deep/**", Allow)],
                &["@/current/deep/a", "@/current/a", "@/other/deep/a"],
            ),
            (
                "a relative denial",
                &[("@/work/**", Allow), (".env*", Deny), ("*.key", Ask)],
                &[
                    ".env.local",
                    "./.env.local",
                    "@/work/.env.local",
                    "a.key",
                    "src/a",
                ],
            ),
            (
                "a relative exception",
                &[("**", Deny), ("target/**", Allow)],
                &[
                    "target/a",
                    "./target/a",
                    "x/../target/a",
                    "@/work/target/a",
                    "a",
                ],
            ),
            (
                "a link out of the workspace",
                &[
                    ("**", Ask),
                    ("@/work/out/**", Allow),
                    ("@/alias/out/**", Allow),
                ],
                &["@/work/out/a", "@/alias/out/a", "@/other/a", "out/a"],
            ),
            (
                "a parent after a link",
                &[("**", Allow), ("@/other/**", Deny), ("@/a", Ask)],
                &["out/a", "out/../a", "out/deep/../a", "link/../a"],
            ),
            (
                "an empty alternative",
                &[("**", Allow), ("@/work/secret{,/**}", Deny)],
                &[
                    "@/work/secret",
                    "secret",
                    "@/work/secret/a",
                    "@/work/secretary",
                ],
            ),
        ];
        let mut differences = Vec::new();
        for (name, rules, paths) in cases {
            let at = |text: &str| text.replacen('@', &linked.root.display().to_string(), 1);
            let rules = rules
                .iter()
                .map(|(pattern, action)| (at(pattern), *action))
                .collect::<Vec<_>>();
            let rules = rules
                .iter()
                .map(|(pattern, action)| (pattern.as_str(), *action))
                .collect::<Vec<_>>();
            let by_text = rules.iter().copied().map(TextRule::new).collect::<Vec<_>>();
            for path in *paths {
                let before =
                    TextRule::decide(&by_text.iter().collect::<Vec<_>>(), Allow, &at(path));
                let [now, ..] = linked.decide("work", &rules, Allow, &at(path));
                if now != before {
                    differences.push(format!("{name}: {path}: {before:?} -> {now:?}"));
                }
            }
        }
        assert_eq!(
            differences,
            [
                // Other names of what a rule denies.
                "another spelling: @/work/./secret/a: Allow -> Deny",
                "another spelling: @/work//secret/a: Allow -> Deny",
                "another spelling: @/work/src/../secret/a: Allow -> Deny",
                "another spelling: secret/a: Allow -> Deny",
                "another spelling: link/a: Allow -> Deny",
                "another spelling: @/alias/secret/a: Allow -> Deny",
                "a rule through a link: @/current/deep/a: Allow -> Deny",
                "a rule through a link: out/deep/a: Allow -> Deny",
                "an exception through a link: @/current/a: Allow -> Deny",
                "a relative denial: ./.env.local: Allow -> Deny",
                // An allowed name in the workspace says nothing about where its link leads.
                "a link out of the workspace: @/work/out/a: Allow -> Ask",
                "a link out of the workspace: @/alias/out/a: Allow -> Ask",
                // `out/..` is the parent of `other`.
                "a parent after a link: out/a: Allow -> Deny",
                "a parent after a link: out/../a: Allow -> Ask",
                "a parent after a link: out/deep/../a: Allow -> Deny",
                // `{,/**}` names the directory as well.
                "an empty alternative: @/work/secret: Allow -> Deny",
                "an empty alternative: secret: Allow -> Deny",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_place_never_allows_what_the_text_of_a_path_does_not() {
        let linked = Linked::new(&[
            ("current", "other"),
            ("alias", "work"),
            ("work/out", "../other"),
            ("work/link", "secret"),
        ]);
        let at = |text: &str| text.replacen('@', &linked.root.display().to_string(), 1);
        let patterns = [
            "*",
            "**",
            "@/work/*",
            "@/work/**",
            "@/alias/**",
            "@/work/secret{,/**}",
            "@/work/./out/../secret/*",
            "@/current/**",
            "@/other/deep/a",
            "@/work/out/**",
            "secret/**",
            "./link/*",
            "*.key",
            "../other/**",
        ]
        .map(at);
        let paths = [
            "a",
            "",
            ".",
            "secret",
            "secret/a.key",
            "./secret//a",
            "link/a",
            "link/../a.key",
            "out/deep/a",
            "out/../work/secret/a",
            "@/work/secret",
            "@/work/secret/../a",
            "@/alias/link/a",
            "@/alias/out/deep/a",
            "@/current/deep/a",
            "@/other/deep/a",
            "@/other/deep/",
        ]
        .map(at);
        let actions = [Action::Allow, Action::Ask, Action::Deny];
        let rules = patterns
            .iter()
            .flat_map(|pattern| actions.map(|action| (pattern.as_str(), action)))
            .collect::<Vec<_>>();
        let by_text = rules.iter().copied().map(TextRule::new).collect::<Vec<_>>();
        for (first, second) in (0..rules.len())
            .flat_map(|first| (first..rules.len()).map(move |second| (first, second)))
        {
            // A pattern has one action.
            if rules[first].0 != rules[second].0 {
                let pair = [rules[first], rules[second]];
                let pair_by_text = [&by_text[first], &by_text[second]];
                let map = pair
                    .iter()
                    .map(|(pattern, action)| ((*pattern).to_owned(), *action))
                    .collect::<BTreeMap<_, _>>();
                for cwd in ["work", "alias"] {
                    let mut places = Places::new(&linked.root.join(cwd));
                    let compiled = places.compile(&map);
                    for path in &paths {
                        let place = places.find(path);
                        for fallback in [Action::Allow, Action::Ask] {
                            let now = compiled
                                .judge(&mut places, &place)
                                .iter()
                                .filter_map(|judgement| judgement.action(fallback))
                                .map(|action| decision_priority(agent_decision(action)))
                                .max()
                                .expect("decision");
                            let before =
                                decision_priority(TextRule::decide(&pair_by_text, fallback, path));
                            assert!(now >= before, "{cwd} {pair:?} {path}");
                        }
                    }
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_found_link_is_readable_only_when_its_target_is() {
        let linked = Linked::new(&[
            ("work/secret/up", "../src"),
            ("work/src/link", "../secret"),
            ("work/src/away", "../../other"),
            ("work/src/inside", "."),
            ("work/named", "../other"),
        ]);
        let secret = linked.at("work/secret/**");
        let select = |rules: &[(&str, Action)], external, named: &str, paths: &[&str]| {
            let config = AgentConfig {
                permission: PermissionConfig {
                    read: rules
                        .iter()
                        .map(|(pattern, action)| ((*pattern).to_owned(), *action))
                        .collect(),
                    external_directory: external,
                    ..PermissionConfig::default()
                },
                ..AgentConfig::default()
            };
            let request = path_request("example.search", &linked.at(named));
            let paths = paths.iter().map(|path| linked.at(path)).collect::<Vec<_>>();
            readable_paths(&config, &request, &linked.root.join("work"), &paths)
        };
        let found = [
            "work/src/a",
            "work/src/link/key",
            "work/src/away",
            "work/src/inside/a",
            "work/secret/up/a",
        ];
        assert_eq!(
            select(&[(&secret, Action::Deny)], Action::Allow, "work", &found),
            [true, false, true, true, false]
        );
        // Approving a directory does not approve where its links lead.
        for (rules, external, elsewhere_in_workspace) in [
            (&[("**", Action::Ask)][..], Action::Allow, false),
            (&[], Action::Ask, true),
        ] {
            assert_eq!(
                select(rules, external, "work/src", &found[..4]),
                [true, elsewhere_in_workspace, false, true],
                "{external:?}"
            );
            // Here the link itself was approved.
            assert_eq!(
                select(rules, external, "work/named", &["work/named/a"]),
                [true]
            );
        }
    }

    fn ordered_config(layers: Vec<CommandPolicyLayer>) -> AgentConfig {
        AgentConfig {
            permission: PermissionConfig {
                command: BTreeMap::from([("*".to_owned(), Action::Deny)]),
                command_policy: Some(CommandPolicy { version: 1, layers }),
                ..PermissionConfig::default()
            },
            ..AgentConfig::default()
        }
    }

    fn layer(command: &[(&str, Action)], words: &[(&str, Action)]) -> CommandPolicyLayer {
        CommandPolicyLayer {
            command: command.iter().map(|(p, a)| ((*p).to_owned(), *a)).collect(),
            command_patterns: words.iter().map(|(p, a)| ((*p).to_owned(), *a)).collect(),
        }
    }

    fn decision(config: &AgentConfig, source: &str) -> AgentDecision {
        let request = request("build", source);
        let enforced = evaluate_tool_call(config, &request, Path::new("/tmp"));
        assert_eq!(
            preview_tool_call(config, &request, Path::new("/tmp")).decision,
            enforced.response.decision
        );
        enforced.response.decision
    }

    #[test]
    fn ordered_last_matching_layer_and_exact_base_carveout() {
        let mut config = ordered_config(vec![
            layer(&[("git *", Action::Deny)], &[]),
            layer(&[], &[("git status", Action::Allow)]),
            layer(&[("cargo *", Action::Ask)], &[]),
        ]);
        config
            .permission
            .command
            .insert("git status".to_owned(), Action::Deny);
        assert_eq!(decision(&config, "git status"), AgentDecision::Allow);
        assert_eq!(decision(&config, "git diff"), AgentDecision::Deny);
        assert_eq!(decision(&config, "cargo test"), AgentDecision::Ask);
        config.permission.command_policy = None;
        config
            .permission
            .command_patterns
            .insert("git status".to_owned(), Action::Allow);
        assert_eq!(decision(&config, "git status"), AgentDecision::Deny);
    }

    #[test]
    fn ordered_same_layer_action_precedence_and_no_match_inheritance() {
        let config = ordered_config(vec![layer(
            &[("git *", Action::Deny), ("git status", Action::Allow)],
            &[("git status", Action::Ask)],
        )]);
        assert_eq!(decision(&config, "git status"), AgentDecision::Deny);
        let config = ordered_config(vec![layer(
            &[("git *", Action::Ask)],
            &[("git status", Action::Allow)],
        )]);
        assert_eq!(decision(&config, "git status"), AgentDecision::Ask);
        assert_eq!(decision(&config, "echo ok"), AgentDecision::Deny);
    }

    #[test]
    fn ordered_siblings_and_redirections_remain_aggregate_restrictive() {
        let mut config = ordered_config(vec![layer(&[], &[("git status", Action::Allow)])]);
        assert_eq!(
            decision(&config, "git status && git diff"),
            AgentDecision::Deny
        );
        assert_eq!(
            decision(&config, "git status > result"),
            AgentDecision::Deny
        );
        config.permission.write.insert("*".to_owned(), Action::Ask);
        assert_eq!(decision(&config, "git status > result"), AgentDecision::Ask);
        config
            .permission
            .write
            .insert("*".to_owned(), Action::Allow);
        assert_eq!(
            decision(&config, "git status > result"),
            AgentDecision::Allow
        );
    }

    #[test]
    fn explicit_grants_survive_restriction_views_but_not_command_restrictions() {
        for source in [
            "MODE=test git status",
            "env MODE=test git status",
            "command git status",
            "exec git status",
            "/usr/bin/git status",
        ] {
            for fallback in [Action::Ask, Action::Deny] {
                let mut base = AgentConfig::default();
                base.permission.command = BTreeMap::from([
                    ("*".to_owned(), fallback),
                    (source.to_owned(), Action::Allow),
                ]);
                let ordered = ordered_config(vec![
                    layer(&[("*", fallback)], &[]),
                    layer(&[(source, Action::Allow)], &[]),
                ]);
                for mut config in [base, ordered] {
                    assert_eq!(decision(&config, source), AgentDecision::Allow, "{source}");
                    if let Some(policy) = config.permission.command_policy.as_mut() {
                        policy
                            .layers
                            .push(layer(&[], &[("git status", Action::Deny)]));
                    } else {
                        config
                            .permission
                            .command_patterns
                            .insert("git status".to_owned(), Action::Deny);
                    }
                    assert_eq!(decision(&config, source), AgentDecision::Deny, "{source}");
                }
            }
        }
        let mut config = AgentConfig::default();
        config.permission.command = BTreeMap::from([
            ("*".to_owned(), Action::Deny),
            ("command git push".to_owned(), Action::Allow),
            ("git push".to_owned(), Action::Deny),
        ]);
        assert_eq!(decision(&config, "command git push"), AgentDecision::Deny);
    }

    /// Every reviewed way to spell a Git command that adds a restriction view, and the plain one.
    fn git_forms(arguments: &str) -> Vec<String> {
        [
            "git",
            "GIT_EDITOR=true git",
            "env git",
            "env GIT_EDITOR=true git",
            "command git",
            "exec git",
            "/usr/bin/git",
            "GIT_EDITOR=true command /usr/bin/git",
        ]
        .map(|prefix| format!("{prefix} {arguments}"))
        .to_vec()
    }

    /// The decision, once enforcement and preview agree on it and on the only winning match, and
    /// the layer of that match.
    fn decision_and_layer(config: &AgentConfig, source: &str) -> (AgentDecision, u32) {
        let request = request(BUILD_AGENT, source);
        let enforced = evaluate_tool_call(config, &request, Path::new("/tmp"));
        let preview = preview_tool_call(config, &request, Path::new("/tmp"));
        assert_eq!(preview.decision, enforced.response.decision, "{source}");
        assert_eq!(preview.matches, enforced.matches, "{source}");
        let winners = preview
            .matches
            .iter()
            .filter(|matched| matched.winning)
            .collect::<Vec<_>>();
        assert_eq!(winners.len(), 1, "{source}: {winners:?}");
        assert_eq!(winners[0].decision, preview.decision, "{source}");
        (preview.decision, winners[0].layer_index)
    }

    /// A base that denies rebases, with `layers` over it.
    fn rebase_denied_below(layers: Vec<CommandPolicyLayer>) -> AgentConfig {
        let mut config = ordered_config(layers);
        config
            .permission
            .command_patterns
            .insert("git <options>* rebase ...".to_owned(), Action::Deny);
        config
    }

    #[test]
    fn a_later_catch_all_allow_holds_for_every_form_of_a_command() {
        let config = rebase_denied_below(vec![layer(&[("*", Action::Allow)], &[])]);
        for source in git_forms("rebase --continue") {
            assert_eq!(
                decision_and_layer(&config, &source),
                (AgentDecision::Allow, 1),
                "{source}"
            );
        }
        assert_eq!(
            decision(
                &config,
                "git rebase origin/master; GIT_EDITOR=true git rebase --continue"
            ),
            AgentDecision::Allow
        );
        // A restriction that only possibly matches is kept for every form.
        for source in git_forms("\"$operation\"") {
            assert_eq!(
                decision_and_layer(&config, &source),
                (AgentDecision::Deny, 0),
                "{source}"
            );
        }
    }

    #[test]
    fn a_catch_all_lifts_nothing_behind_variables_that_may_change_the_command() {
        let config = rebase_denied_below(vec![layer(&[("*", Action::Allow)], &[])]);
        for (prefix, expected) in [
            ("PATH=/tmp/x", AgentDecision::Deny),
            ("PATH=/tmp/x command", AgentDecision::Deny),
            ("env PATH=/tmp/x command", AgentDecision::Deny),
            ("command env PATH=/tmp/x", AgentDecision::Deny),
            ("command env PATH=/tmp/x env CI=1", AgentDecision::Deny),
            ("CI=1 exec env PATH=/tmp/x command", AgentDecision::Deny),
            ("command env CI=1", AgentDecision::Allow),
            (
                "CI=1 exec env GIT_EDITOR=true command",
                AgentDecision::Allow,
            ),
        ] {
            for program in ["git", "/usr/bin/git"] {
                assert_eq!(
                    decision(&config, &format!("{prefix} {program} rebase --continue")),
                    expected,
                    "{prefix} {program}"
                );
            }
        }
    }

    #[test]
    fn specific_denials_hold_beside_and_above_a_catch_all_allow() {
        let denials = [
            ("git <options>* merge ...", Action::Deny),
            ("git <options>* pull ...", Action::Deny),
            ("git <options>* push --force ...", Action::Deny),
        ];
        let above = rebase_denied_below(vec![
            layer(&[("*", Action::Allow)], &[]),
            layer(&[], &denials),
        ]);
        let beside = rebase_denied_below(vec![layer(&[("*", Action::Allow)], &denials)]);
        for (config, denying_layer) in [(above, 2), (beside, 1)] {
            for arguments in ["merge topic", "pull", "push --force origin topic"] {
                for source in git_forms(arguments) {
                    assert_eq!(
                        decision_and_layer(&config, &source),
                        (AgentDecision::Deny, denying_layer),
                        "{source}"
                    );
                }
            }
            for arguments in ["rebase --continue", "push origin topic"] {
                for source in git_forms(arguments) {
                    assert_eq!(decision(&config, &source), AgentDecision::Allow, "{source}");
                }
            }
        }
    }

    #[test]
    fn a_catch_all_relaxes_a_restriction_view_only_to_its_own_action() {
        let asks = rebase_denied_below(vec![layer(&[("*", Action::Ask)], &[])]);
        for source in git_forms("rebase --continue") {
            assert_eq!(
                decision_and_layer(&asks, &source),
                (AgentDecision::Ask, 1),
                "{source}"
            );
        }
        // A grant of the wrapped form lifts the catch-all, not the denial of the command itself.
        for (source, inherited) in [
            ("command git rebase", AgentDecision::Deny),
            ("command git status", AgentDecision::Allow),
        ] {
            let config = rebase_denied_below(vec![
                layer(&[("*", Action::Deny)], &[]),
                layer(&[(source, Action::Allow)], &[]),
            ]);
            assert_eq!(decision(&config, source), inherited, "{source}");
        }
        // A later catch-all replaces an earlier one, so it takes back what that one allowed.
        for grant in ["command git *", "GIT_EDITOR=true *"] {
            for (last, expected, deciding_layer) in [
                (Action::Deny, AgentDecision::Deny, 0),
                (Action::Ask, AgentDecision::Ask, 2),
                (Action::Allow, AgentDecision::Allow, 3),
            ] {
                let config = rebase_denied_below(vec![
                    layer(&[("*", Action::Allow)], &[]),
                    layer(&[("*", last)], &[]),
                    layer(&[(grant, Action::Allow)], &[]),
                ]);
                let prefix = grant.trim_end_matches('*').trim_end_matches("git ");
                assert_eq!(
                    decision_and_layer(&config, &format!("{prefix}git rebase --continue")),
                    (expected, deciding_layer),
                    "{grant} above {last:?}"
                );
                // Without a restriction of the command itself, the grant holds.
                assert_eq!(
                    decision(&config, &format!("{prefix}git status")),
                    AgentDecision::Allow,
                    "{grant} above {last:?}"
                );
            }
        }
        // A command-specific rule between them ends the effect of the earlier catch-all.
        let config = rebase_denied_below(vec![
            layer(&[("*", Action::Allow)], &[]),
            layer(&[], &[("git rebase ...", Action::Ask)]),
            layer(&[("*", Action::Deny)], &[]),
            layer(&[("command git *", Action::Allow)], &[]),
        ]);
        assert_eq!(
            decision_and_layer(&config, "command git rebase"),
            (AgentDecision::Ask, 2)
        );
        // An ask catch-all neither tightens an inherited ask nor adds one of its own.
        let mut config = ordered_config(vec![
            layer(&[], &[("git fetch", Action::Ask)]),
            layer(&[("*", Action::Ask)], &[]),
            layer(&[("command git *", Action::Allow)], &[]),
        ]);
        assert_eq!(
            decision_and_layer(&config, "command git fetch"),
            (AgentDecision::Ask, 1)
        );
        assert_eq!(
            decision(&config, "command git status"),
            AgentDecision::Allow
        );
        // Without ordered layers a catch-all stays the least specific rule.
        config.permission.command_policy = None;
        config.permission.command = BTreeMap::from([("*".to_owned(), Action::Allow)]);
        config
            .permission
            .command_patterns
            .insert("git rebase ...".to_owned(), Action::Deny);
        for source in git_forms("rebase --continue") {
            assert_eq!(decision(&config, &source), AgentDecision::Deny, "{source}");
        }
    }

    #[test]
    fn a_denial_names_its_layer_and_the_view_that_matched() {
        let config = rebase_denied_below(Vec::new());
        let reason = |config: &AgentConfig, source: &str| {
            evaluate_tool_call(config, &request(BUILD_AGENT, source), Path::new("/tmp"))
                .response
                .reason
                .unwrap()
        };
        let plain = reason(&config, "git rebase");
        assert!(plain.contains("'git <options>* rebase ...' of command policy layer 0"));
        assert!(!plain.contains("prefix"), "{plain}");
        let config = rebase_denied_below(vec![
            layer(&[("*", Action::Allow)], &[]),
            layer(&[], &[("git merge", Action::Deny)]),
        ]);
        let wrapped = reason(&config, "command git merge");
        assert!(
            wrapped.contains(
                "candidate 'git merge' (the command without prefix and path) \
                 matched rule 'git merge' of command policy layer 2"
            ),
            "{wrapped}"
        );
        let missing = reason(&ordered_config(Vec::new()), "git merge");
        assert!(missing.contains("layer 0"), "{missing}");
        let mut unmatched = AgentConfig::default();
        unmatched.permission.command.clear();
        let unmatched = reason(&unmatched, "git merge");
        assert!(!unmatched.contains("layer"), "{unmatched}");
    }

    #[test]
    fn every_launcher_view_rejects_unresolved_source_and_executables() {
        let configs = [
            AgentConfig {
                permission: PermissionConfig {
                    command: BTreeMap::from([("*".to_owned(), Action::Allow)]),
                    ..PermissionConfig::default()
                },
                ..AgentConfig::default()
            },
            ordered_config(vec![layer(&[("*", Action::Allow)], &[])]),
        ];
        for config in &configs {
            for prefix in [
                "",
                "command ",
                "command -p -- ",
                "command command ",
                "command env ",
                "env command ",
                "exec command ",
            ] {
                for executable in ["eval", ".", "source", "\"$tool\""] {
                    let source = format!("{prefix}{executable} 'printf ok'");
                    let result = evaluate_tool_call(
                        config,
                        &request(BUILD_AGENT, &source),
                        Path::new("/tmp"),
                    );
                    assert_eq!(result.response.decision, AgentDecision::Deny, "{source}");
                    assert_eq!(
                        preview_tool_call(
                            config,
                            &request(BUILD_AGENT, &source),
                            Path::new("/tmp")
                        )
                        .decision,
                        AgentDecision::Deny,
                        "{source}"
                    );
                }
            }
            for source in [
                "command -v eval",
                "command -V eval",
                "printf %s eval",
                "command printf %s eval",
            ] {
                assert_eq!(decision(config, source), AgentDecision::Allow, "{source}");
            }
        }
    }

    #[test]
    fn enforcement_and_diagnostics_share_each_symbolic_classification() {
        let patterns = [
            ("cmd ...", Action::Allow),
            ("cmd bad ...", Action::Deny),
            ("cmd push ...", Action::Ask),
        ];
        let base = AgentConfig {
            permission: PermissionConfig {
                command: BTreeMap::from([("*".to_owned(), Action::Allow)]),
                command_patterns: patterns
                    .iter()
                    .map(|(pattern, action)| ((*pattern).to_owned(), *action))
                    .collect(),
                ..PermissionConfig::default()
            },
            ..AgentConfig::default()
        };
        let ordered = ordered_config(vec![
            layer(&[("*", Action::Allow)], &patterns),
            layer(&[], &patterns),
        ]);
        for (config, expected_count) in [(&base, 3), (&ordered, 6)] {
            for source in ["cmd \"$arg\"", "command env cmd \"$arg\""] {
                word_patterns::CLASSIFICATIONS.with(|count| count.set(0));
                let result =
                    evaluate_tool_call(config, &request(BUILD_AGENT, source), Path::new("/tmp"));
                assert_eq!(result.response.decision, AgentDecision::Deny);
                word_patterns::CLASSIFICATIONS
                    .with(|count| assert_eq!(count.get(), expected_count, "{source}"));
                let winners = result
                    .matches
                    .iter()
                    .filter(|matched| matched.winning)
                    .collect::<Vec<_>>();
                assert_eq!(winners.len(), 1);
                assert_eq!(winners[0].decision, AgentDecision::Deny);
                assert!(winners[0].uncertain);
            }
        }
    }

    #[test]
    fn excessive_wrapper_work_fails_closed_before_matching_all_suffixes() {
        let config = AgentConfig {
            permission: PermissionConfig {
                command: BTreeMap::from([("*".to_owned(), Action::Allow)]),
                ..PermissionConfig::default()
            },
            ..AgentConfig::default()
        };
        assert_eq!(
            decision(&config, &format!("{}printf ok", "command ".repeat(100))),
            AgentDecision::Allow
        );
        let source = format!("{}printf ok", "command ".repeat(3200));
        let result = evaluate_tool_call(&config, &request(BUILD_AGENT, &source), Path::new("/tmp"));
        assert_eq!(result.response.decision, AgentDecision::Deny);
        assert!(result.response.reason.unwrap().contains("work allowance"));
        // Env-only chains are consumed in a single forward pass, not rejected by depth.
        assert_eq!(
            decision(&config, &format!("{}printf ok", "env ".repeat(3200))),
            AgentDecision::Allow
        );
    }

    #[test]
    fn env_launcher_options_are_consistent_inside_and_outside_wrappers() {
        for prefix in ["", "command ", "exec "] {
            for env in [
                "env -C /tmp",
                "env --chdir=/tmp",
                "env -i -u HOME MODE=test",
                "env -- MODE=test",
            ] {
                let mut config = AgentConfig::default();
                config
                    .permission
                    .command
                    .insert("*".to_owned(), Action::Allow);
                let source = format!("{prefix}{env} git status");
                assert_eq!(decision(&config, &source), AgentDecision::Allow, "{source}");
                config
                    .permission
                    .command_patterns
                    .insert("git status".to_owned(), Action::Deny);
                assert_eq!(decision(&config, &source), AgentDecision::Deny, "{source}");
            }
            for env in [
                "env -C",
                "env -C \"$DIR\"",
                "env -u",
                "env -S 'git status'",
                "env $ARGS",
            ] {
                let mut config = AgentConfig::default();
                config
                    .permission
                    .command
                    .insert("*".to_owned(), Action::Allow);
                let source = format!("{prefix}{env}");
                assert_eq!(decision(&config, &source), AgentDecision::Deny, "{source}");
            }
        }
    }

    #[test]
    fn execution_views_keep_symbolic_restrictions_and_specificity() {
        for source in ["command git \"$ACTION\"", "exec /usr/bin/git \"$ACTION\""] {
            for action in [Action::Ask, Action::Deny] {
                for words in [false, true] {
                    let mut config = AgentConfig::default();
                    config
                        .permission
                        .command
                        .insert("*".to_owned(), Action::Allow);
                    if words {
                        config
                            .permission
                            .command_patterns
                            .insert("git push ...".to_owned(), action);
                    } else {
                        config
                            .permission
                            .command
                            .insert("git push *".to_owned(), action);
                    }
                    let expected = agent_decision(action);
                    let result = evaluate_tool_call(
                        &config,
                        &request(BUILD_AGENT, source),
                        Path::new("/tmp"),
                    );
                    assert_eq!(result.response.decision, expected, "{source}");
                    assert_eq!(
                        result.response.shell.unwrap().match_certainty.as_deref(),
                        Some("possible")
                    );
                    assert_eq!(decision(&config, source), expected, "{source}");
                }
            }
        }
        let mut config = AgentConfig::default();
        config.permission.command = BTreeMap::from([
            ("*".to_owned(), Action::Deny),
            ("command git status".to_owned(), Action::Allow),
        ]);
        config
            .permission
            .command
            .insert("git *".to_owned(), Action::Deny);
        config
            .permission
            .command
            .insert("git status".to_owned(), Action::Allow);
        assert_eq!(
            decision(&config, "command git status"),
            AgentDecision::Allow
        );
    }

    #[test]
    fn configured_allows_do_not_prompt_but_execution_views_preserve_denials() {
        let mut config = AgentConfig::default();
        config
            .permission
            .command
            .insert("*".to_owned(), Action::Allow);
        config
            .permission
            .command_patterns
            .insert("git <options>* push ...".to_owned(), Action::Deny);
        for source in [
            "git push",
            "git -C /tmp push",
            "git -c key=value push",
            "git --git-dir=/tmp/repo push",
            "git --no-optional-locks push",
            "env git push",
            "env -i NAME=value /usr/bin/git -C /tmp push",
            "env -- NAME=value git push",
            "command -- git push",
            "command -p git push",
            "exec git push",
            "exec -a name git push",
            "/usr/bin/git push",
            "./git push",
            "NAME=value git push",
            "NAME=value /usr/bin/git push",
            "env -C /tmp command /usr/bin/git push",
            "git -C \"$HOME\" push",
            "git \"$OPERATION\"",
            "git status; env git push",
        ] {
            let result =
                evaluate_tool_call(&config, &request(BUILD_AGENT, source), Path::new("/tmp"));
            assert_eq!(result.response.decision, AgentDecision::Deny, "{source}");
        }
        for source in [
            "BCODE_CONFIG=/tmp/config bcode permission check --help",
            "NAME=value git status",
            "printf '%s' \"$HOME\"",
            "env NAME=value git status",
            "command -v git",
            "exec git status",
            "git status",
        ] {
            assert_eq!(decision(&config, source), AgentDecision::Allow, "{source}");
        }
        for source in [
            "env -S 'git push'",
            "env $ARGS",
            "command $EXEC",
            "exec -a $NAME git push",
        ] {
            assert_eq!(decision(&config, source), AgentDecision::Deny, "{source}");
        }
        let mut restrictive = AgentConfig::default();
        restrictive
            .permission
            .command
            .insert("*".to_owned(), Action::Deny);
        restrictive
            .permission
            .command_patterns
            .insert("git status".to_owned(), Action::Allow);
        for source in [
            "/usr/bin/git status",
            "command git status",
            "exec git status",
        ] {
            assert_eq!(
                decision(&restrictive, source),
                AgentDecision::Deny,
                "{source}"
            );
        }
        for source in ["env git status", "NAME=value git status"] {
            assert_eq!(
                decision(&restrictive, source),
                AgentDecision::Allow,
                "{source}"
            );
        }
        config.permission.command_policy = Some(CommandPolicy::default());
        assert_eq!(
            decision(&config, "env git -C /tmp push"),
            AgentDecision::Deny
        );
        assert_eq!(
            decision(&config, "NAME=value git status"),
            AgentDecision::Allow
        );
    }

    #[test]
    fn ordered_dynamic_commands_remain_conservative_and_assignments_are_transparent() {
        let config = ordered_config(vec![layer(&[("*", Action::Allow)], &[])]);
        for source in ["$EXEC status", "\"$EXEC\" status"] {
            assert_ne!(decision(&config, source), AgentDecision::Allow, "{source}");
        }
        for source in ["git $ARGS", "NAME=value git status"] {
            assert_eq!(decision(&config, source), AgentDecision::Allow, "{source}");
        }
        let config = ordered_config(vec![layer(
            &[("*", Action::Allow)],
            &[("git status", Action::Deny)],
        )]);
        assert_eq!(
            decision(&config, "NAME=value git status"),
            AgentDecision::Deny
        );
        let config = ordered_config(vec![
            layer(&[], &[("git status", Action::Deny)]),
            layer(&[("*", Action::Allow)], &[("git status", Action::Allow)]),
        ]);
        assert_eq!(
            decision(&config, "NAME=value git status"),
            AgentDecision::Allow
        );
        assert_eq!(decision(&config, "git status"), AgentDecision::Allow);
    }

    #[test]
    fn environment_prefixes_preserve_all_command_actions_and_preview() {
        for action in [Action::Allow, Action::Ask, Action::Deny] {
            let configs = [
                AgentConfig {
                    permission: PermissionConfig {
                        command: BTreeMap::from([
                            ("*".to_owned(), Action::Deny),
                            ("git status".to_owned(), action),
                        ]),
                        ..PermissionConfig::default()
                    },
                    ..AgentConfig::default()
                },
                ordered_config(vec![
                    layer(&[("*", Action::Deny)], &[]),
                    layer(&[], &[("git status", action)]),
                ]),
            ];
            for config in configs {
                for source in [
                    "git status",
                    "MODE=test git status",
                    "MODE=$VALUE git status",
                    "A=1 B=2 git 'status'",
                    "env MODE=test git status",
                    "env MODE=\"$VALUE\" git status",
                    "env 'MODE=test value' git status",
                    "/usr/bin/env -i MODE=test git status",
                    "env -u MODE -- git status",
                    "env --unset=MODE git status",
                    "env env MODE=test git status",
                ] {
                    let request = request(BUILD_AGENT, source);
                    let result = evaluate_tool_call(&config, &request, Path::new("/tmp"));
                    assert_eq!(result.response.decision, agent_decision(action), "{source}");
                    let preview = preview_tool_call(&config, &request, Path::new("/tmp"));
                    assert_eq!(preview.decision, result.response.decision, "{source}");
                    assert!(
                        preview
                            .matches
                            .iter()
                            .any(|rule| rule.winning && rule.decision == agent_decision(action)),
                        "{source}"
                    );
                }
            }
        }
    }

    #[test]
    fn explicit_environment_globs_and_nested_execution_remain_enforced() {
        let config = AgentConfig {
            permission: PermissionConfig {
                command: BTreeMap::from([
                    ("*".to_owned(), Action::Allow),
                    ("MODE=restricted *".to_owned(), Action::Deny),
                    ("env MODE=review *".to_owned(), Action::Ask),
                    ("dangerous".to_owned(), Action::Deny),
                ]),
                ..PermissionConfig::default()
            },
            ..AgentConfig::default()
        };
        assert_eq!(
            decision(&config, "MODE=restricted git status"),
            AgentDecision::Deny
        );
        assert_eq!(
            decision(&config, "env MODE=review git status"),
            AgentDecision::Ask
        );
        for source in [
            "MODE=$(dangerous) git status",
            "MODE=$(dangerous); git status",
            "env MODE=$(dangerous) git status",
            "MODE=`dangerous` git status",
            "env MODE=x dangerous",
            "MODE=x git status; dangerous",
            "env -S 'dangerous'",
            "env MODE=x eval dangerous",
            "env MODE=x source script",
        ] {
            assert_eq!(decision(&config, source), AgentDecision::Deny, "{source}");
        }
    }

    #[test]
    fn ordered_dynamic_restrictions_cannot_be_erased_by_later_exceptions() {
        for action in [Action::Deny, Action::Ask] {
            let config = ordered_config(vec![
                layer(&[("*", Action::Allow)], &[("git stash ...", action)]),
                layer(&[], &[("git ...", Action::Allow)]),
            ]);
            assert_eq!(decision(&config, "git \"$op\""), agent_decision(action));
            assert_eq!(
                decision(&config, "git diff \"$args\""),
                AgentDecision::Allow
            );
            // Known argv retains the existing last-matching-layer exception semantics.
            assert_eq!(decision(&config, "git stash show"), AgentDecision::Allow);
        }
        let config = ordered_config(vec![
            layer(&[("*", Action::Allow), ("git stash *", Action::Deny)], &[]),
            layer(&[("git *", Action::Allow)], &[]),
        ]);
        assert_eq!(decision(&config, "git $args"), AgentDecision::Deny);
    }

    #[test]
    fn symbolic_decision_diagnostics_distinguish_possible_restrictions() {
        let config = AgentConfig {
            permission: PermissionConfig {
                command: BTreeMap::from([("*".to_owned(), Action::Allow)]),
                command_patterns: BTreeMap::from([("git push ...".to_owned(), Action::Ask)]),
                ..PermissionConfig::default()
            },
            ..AgentConfig::default()
        };
        let result = evaluate_tool_call(
            &config,
            &request(BUILD_AGENT, "git \"$op\""),
            Path::new("/tmp"),
        );
        assert_eq!(result.response.decision, AgentDecision::Ask);
        assert!(
            result
                .matches
                .iter()
                .any(|rule| rule.winning && rule.uncertain && rule.decision == AgentDecision::Ask)
        );
        assert!(result.response.reason.unwrap().contains("possible match"));
    }

    #[test]
    fn ordered_invalid_policy_denies_even_when_nonmatching() {
        let mut config = ordered_config(vec![layer(&[("*", Action::Allow)], &[])]);
        config.permission.command_policy.as_mut().unwrap().version = 2;
        assert_eq!(decision(&config, "git status"), AgentDecision::Deny);
        config.permission.command_policy.as_mut().unwrap().version = 1;
        config
            .permission
            .command_policy
            .as_mut()
            .unwrap()
            .layers
            .push(layer(&[], &[("[", Action::Deny)]));
        assert_eq!(decision(&config, "git status"), AgentDecision::Deny);
    }

    #[test]
    fn large_base_policy_remains_enforced_after_cached_configuration_changes() {
        let mut config = AgentConfig::default();
        config
            .permission
            .command
            .insert("*".to_owned(), Action::Allow);
        config.permission.command_patterns = (0..2048)
            .map(|i| (format!("unused-{i} ..."), Action::Deny))
            .collect();
        assert_eq!(decision(&config, "git status"), AgentDecision::Allow);
        assert_eq!(decision(&config, "unused-2047"), AgentDecision::Deny);
        config
            .permission
            .command_patterns
            .insert("git status".to_owned(), Action::Deny);
        assert_eq!(decision(&config, "git status"), AgentDecision::Deny);
        config
            .permission
            .command_patterns
            .insert("cmd []".to_owned(), Action::Allow);
        let failed =
            evaluate_tool_call(&config, &request("build", "git status"), Path::new("/tmp"));
        assert_eq!(failed.response.decision, AgentDecision::Deny);
        assert!(
            failed
                .response
                .reason
                .as_deref()
                .unwrap()
                .contains("command policy layer 0")
        );
    }

    #[test]
    fn ordered_policy_accepts_large_rule_sets_and_many_layers() {
        let oversized = CommandPolicyLayer {
            command: (0..2048)
                .map(|i| (format!("unused-{i}"), Action::Allow))
                .collect(),
            command_patterns: (0..512)
                .map(|i| (format!("unused-{i} ..."), Action::Deny))
                .collect(),
        };
        let mut layers = vec![CommandPolicyLayer::default(); 80];
        layers.push(oversized);
        layers.push(layer(&[("*", Action::Allow)], &[]));
        let config = ordered_config(layers);
        assert_eq!(decision(&config, "git status"), AgentDecision::Allow);
        assert_eq!(decision(&config, "unused-511"), AgentDecision::Allow);
    }

    #[test]
    fn preview_matches_use_safe_locators_and_per_leaf_winners() {
        let config = ordered_config(vec![
            layer(&[("git *", Action::Deny)], &[]),
            layer(&[], &[("git status", Action::Allow)]),
        ]);
        let preview = preview_tool_call(
            &config,
            &request("build", "git status && git diff"),
            Path::new("/tmp"),
        );
        assert_eq!(preview.decision, AgentDecision::Deny);
        let winners: Vec<_> = preview.matches.iter().filter(|m| m.winning).collect();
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
            preview
                .matches
                .iter()
                .all(|m| m.rule_kind == "command" || m.rule_kind == "command_patterns")
        );
    }

    #[test]
    fn preview_matches_report_uncertainty_and_regex_flags_without_text() {
        let config = ordered_config(vec![layer(&[], &[("git /stash/i ...", Action::Deny)])]);
        let preview = preview_tool_call(
            &config,
            &request("build", "git $SECRET_ARGUMENT"),
            Path::new("/tmp"),
        );
        let matched = preview
            .matches
            .iter()
            .find(|m| m.rule_kind == "command_patterns")
            .unwrap();
        assert_eq!(matched.regex_flags, ["i"]);
        assert!(matched.uncertain);
        assert!(matched.winning);
        assert!(!format!("{preview:?}").contains("SECRET_ARGUMENT"));
        assert!(!format!("{preview:?}").contains("stash"));
    }

    #[test]
    fn preview_exact_legacy_deny_category_is_not_replaced_by_identical_word_rule() {
        let config = AgentConfig {
            permission: PermissionConfig {
                command: BTreeMap::from([("git status".to_owned(), Action::Deny)]),
                command_patterns: BTreeMap::from([("git status".to_owned(), Action::Deny)]),
                ..PermissionConfig::default()
            },
            ..AgentConfig::default()
        };
        let preview =
            preview_tool_call(&config, &request("build", "git status"), Path::new("/tmp"));
        let winners: Vec<_> = preview.matches.iter().filter(|m| m.winning).collect();
        assert_eq!(winners.len(), 1);
        assert_eq!(winners[0].rule_kind, "command");
        assert_eq!(winners[0].rule_index, 0);
    }

    #[test]
    fn preview_regex_metadata_handles_escaped_delimiters_and_quoted_literals() {
        for (pattern, source, flags, broad) in [
            (r"cmd /a\/b/im", "cmd a/b", vec!["im".to_owned()], true),
            (r"cmd /[/]/s", "cmd /", vec!["s".to_owned()], true),
            (r"cmd '/secret/i'", "cmd /secret/i", Vec::new(), false),
        ] {
            let config = ordered_config(vec![layer(&[], &[(pattern, Action::Allow)])]);
            let preview = preview_tool_call(&config, &request("build", source), Path::new("/tmp"));
            let winner = preview
                .matches
                .iter()
                .find(|m| m.winning)
                .expect("word rule matched");
            assert_eq!(winner.regex_flags, flags, "{pattern}");
            assert_eq!(winner.broad, broad, "{pattern}");
        }
    }

    #[test]
    fn literal_process_requires_separate_executable_and_all_resource_permissions() {
        let mut input = request("build", "unused");
        input.tool_name = "recap.create".into();
        input.aliases.clear();
        input.operation = ToolPolicyOperation::Process {
            executable: "ffmpeg".into(),
            arguments: vec!["-i".into(), "/tmp/input".into()],
            working_directory: None,
            read_paths: vec!["/tmp/input".into()],
            write_paths: vec!["/tmp/output".into()],
            network_urls: Vec::new(),
        };
        let mut config = AgentConfig {
            tools: BTreeMap::from([("recap.create".into(), true)]),
            ..Default::default()
        };
        config.permission.external_directory = Action::Allow;
        assert_eq!(
            evaluate_tool_call(&config, &input, Path::new("/tmp"))
                .response
                .decision,
            AgentDecision::Deny
        );
        config.tools.insert("process.ffmpeg".into(), true);
        config
            .permission
            .tools
            .insert("process.ffmpeg".into(), Action::Allow);
        config
            .permission
            .write
            .insert("/tmp/output".into(), Action::Deny);
        assert_eq!(
            evaluate_tool_call(&config, &input, Path::new("/tmp"))
                .response
                .decision,
            AgentDecision::Deny
        );
        config
            .permission
            .write
            .insert("/tmp/output".into(), Action::Allow);
        assert_eq!(
            evaluate_tool_call(&config, &input, Path::new("/tmp"))
                .response
                .decision,
            AgentDecision::Allow
        );
        config
            .permission
            .read
            .insert("/tmp/input".into(), Action::Deny);
        assert_eq!(
            evaluate_tool_call(&config, &input, Path::new("/tmp"))
                .response
                .decision,
            AgentDecision::Deny
        );
    }

    #[test]
    fn compound_resources_require_every_child_and_reject_nesting() {
        let mut input = request("build", "true");
        input.tool_name = "recap.refine".into();
        input.aliases.clear();
        let config = AgentConfig {
            tools: BTreeMap::from([("recap.refine".into(), true)]),
            permission: PermissionConfig {
                external_directory: Action::Allow,
                read: BTreeMap::from([("/tmp/source".into(), Action::Allow)]),
                write: BTreeMap::from([("/tmp/output".into(), Action::Deny)]),
                ..Default::default()
            },
            ..Default::default()
        };
        input.operation = ToolPolicyOperation::Compound {
            operations: vec![
                ToolPolicyOperation::Read {
                    paths: vec!["/tmp/source".into()],
                },
                ToolPolicyOperation::Write {
                    paths: vec!["/tmp/output".into()],
                    category: "write".into(),
                },
            ],
        };
        assert_eq!(
            evaluate_tool_call(&config, &input, Path::new("/tmp"))
                .response
                .decision,
            AgentDecision::Deny
        );
        input.operation = ToolPolicyOperation::Compound {
            operations: vec![ToolPolicyOperation::Compound {
                operations: vec![ToolPolicyOperation::ReadOnly],
            }],
        };
        assert_eq!(
            evaluate_tool_call(&config, &input, Path::new("/tmp"))
                .response
                .decision,
            AgentDecision::Deny
        );
    }

    fn request(agent_id: &str, command: &str) -> EvaluateToolCallRequest {
        EvaluateToolCallRequest {
            client_profile: None,
            claimed: false,
            session_id: bcode_session_models::SessionId::new(),
            agent_id: agent_id.to_string(),
            tool_name: "shell.run".to_string(),
            operation: ToolPolicyOperation::Command {
                command: Some(command.to_string()),
                working_directory: None,
                analysis: bcode_shell_command_analysis::analyze(
                    &bcode_shell_command_analysis_models::ShellAnalysisRequest::posix(command),
                )
                .ok(),
                analysis_error: None,
            },
            aliases: vec!["command".to_string()],
            requires_permission: true,
            policy_profile: None,
            cwd: Some("/tmp/project".to_string()),
            authorized_worktree: None,
            effective_config_toml: None,
        }
    }

    #[test]
    fn active_tools_return_exact_enabled_tool_ids() {
        let config = AgentConfig {
            accent: None,
            tools: BTreeMap::from([
                ("example.read".to_string(), true),
                ("example.write".to_string(), false),
            ]),
            permission: PermissionConfig::default(),
        };
        let tools = active_tools_for(&config);

        assert_eq!(tools, vec!["example.read".to_string()]);
    }

    #[test]
    fn shell_diagnostic_contains_complete_winning_context() {
        let config = AgentConfig {
            accent: None,
            tools: BTreeMap::from([("shell.run".to_owned(), true)]),
            permission: PermissionConfig {
                command: BTreeMap::from([
                    ("printf *".to_owned(), Action::Allow),
                    ("rm *".to_owned(), Action::Deny),
                ]),
                ..PermissionConfig::default()
            },
        };
        let source = "printf ok; rm generated";
        let result = evaluate_tool_call(
            &config,
            &request(BUILD_AGENT, source),
            Path::new("/tmp/project"),
        );
        let diagnostic = result.response.shell.expect("shell diagnostic");
        assert_eq!(diagnostic.original_source, source);
        assert_eq!(diagnostic.subject, "rm generated");
        assert_eq!(
            diagnostic
                .span
                .map(|span| &source[span.start as usize..span.end as usize]),
            Some("rm generated")
        );
        assert_eq!(
            diagnostic.dialect,
            bcode_shell_command_analysis_models::ShellDialect::Posix
        );
        assert_eq!(diagnostic.match_candidate, "rm generated");
        assert_eq!(diagnostic.matched_rule, "rm *");
        assert_eq!(diagnostic.subject_kind, ShellPolicySubjectKind::Command);
        assert_eq!(diagnostic.subject_decision, AgentDecision::Deny);
        assert_eq!(diagnostic.aggregate_decision, AgentDecision::Deny);
        assert_eq!(diagnostic.remember_patterns, vec!["rm generated", "rm *"]);
        assert!(diagnostic.aggregate_reason.contains("deny > ask > allow"));
        assert_eq!(result.command_part.as_deref(), Some("rm generated"));
    }

    #[test]
    fn remembered_patterns_require_static_unprefixed_executable_subjects() {
        let config = AgentConfig {
            accent: None,
            tools: BTreeMap::from([("shell.run".to_owned(), true)]),
            permission: PermissionConfig {
                command: BTreeMap::from([("*".to_owned(), Action::Ask)]),
                ..PermissionConfig::default()
            },
        };
        let static_result = evaluate_tool_call(
            &config,
            &request(BUILD_AGENT, "printf ok"),
            Path::new("/tmp/project"),
        );
        assert_eq!(
            static_result.response.shell.unwrap().remember_patterns,
            vec!["printf ok", "printf *"]
        );
        for source in ["GIT_PAGER=cat git show HEAD", "\"$cmd\" ok"] {
            let result = evaluate_tool_call(
                &config,
                &request(BUILD_AGENT, source),
                Path::new("/tmp/project"),
            );
            assert!(
                result
                    .response
                    .shell
                    .is_none_or(|diagnostic| diagnostic.remember_patterns.is_empty()),
                "unsafe remembered pattern for {source}"
            );
        }
    }

    #[test]
    fn canonical_words_do_not_drop_options_or_override_more_specific_original_rules() {
        let config = AgentConfig {
            accent: None,
            tools: BTreeMap::from([("shell.run".to_owned(), true)]),
            permission: PermissionConfig {
                command: BTreeMap::from([
                    ("*".to_owned(), Action::Allow),
                    ("git diff *".to_owned(), Action::Deny),
                ]),
                ..PermissionConfig::default()
            },
        };
        let denied = evaluate_tool_call(
            &config,
            &request(BUILD_AGENT, "git 'diff' --stat"),
            Path::new("/tmp/project"),
        );
        assert_eq!(denied.response.decision, AgentDecision::Deny);
        assert_eq!(denied.matched_rule.as_deref(), Some("git diff *"));

        let allowed = evaluate_tool_call(
            &config,
            &request(BUILD_AGENT, "git --no-pager diff --stat"),
            Path::new("/tmp/project"),
        );
        assert_eq!(allowed.response.decision, AgentDecision::Allow);

        let config = AgentConfig {
            permission: PermissionConfig {
                command: BTreeMap::from([
                    ("*".to_owned(), Action::Allow),
                    ("git 'diff' --stat".to_owned(), Action::Deny),
                    ("git diff *".to_owned(), Action::Allow),
                ]),
                ..PermissionConfig::default()
            },
            ..config
        };
        let denied = evaluate_tool_call(
            &config,
            &request(BUILD_AGENT, "git 'diff' --stat"),
            Path::new("/tmp/project"),
        );
        assert_eq!(denied.response.decision, AgentDecision::Deny);
        assert_eq!(denied.matched_rule.as_deref(), Some("git 'diff' --stat"));
    }

    #[test]
    fn configured_denials_match_quoted_static_arguments_for_any_command() {
        let config = AgentConfig {
            accent: None,
            tools: BTreeMap::new(),
            permission: PermissionConfig {
                command: BTreeMap::from([
                    ("*".to_owned(), Action::Allow),
                    ("git stash".to_owned(), Action::Deny),
                    ("git stash pop".to_owned(), Action::Deny),
                    ("docker run *".to_owned(), Action::Deny),
                ]),
                ..PermissionConfig::default()
            },
        };
        for source in [
            "git stash",
            "git 'stash'",
            "git st\"ash\"",
            "git 'stash' pop",
            "docker 'run' image",
        ] {
            let result = evaluate_tool_call(
                &config,
                &request(BUILD_AGENT, source),
                Path::new("/tmp/project"),
            );
            assert_eq!(result.response.decision, AgentDecision::Deny, "{source}");
        }
        // An exact rule does not cover unlisted subcommands under glob semantics.
        let result = evaluate_tool_call(
            &config,
            &request(BUILD_AGENT, "git stash push"),
            Path::new("/tmp/project"),
        );
        assert_eq!(result.response.decision, AgentDecision::Allow);
    }

    #[test]
    fn word_patterns_match_static_words_with_explicit_precedence() {
        let config = AgentConfig {
            accent: None,
            tools: BTreeMap::new(),
            permission: PermissionConfig {
                command: BTreeMap::from([("*".to_owned(), Action::Allow)]),
                command_patterns: BTreeMap::from([
                    ("git stash ...".to_owned(), Action::Deny),
                    ("git [--no-pager] diff ...".to_owned(), Action::Allow),
                    ("git [--no-pager] stash ...".to_owned(), Action::Deny),
                ]),
                ..PermissionConfig::default()
            },
        };
        for source in [
            "git stash",
            "git stash push",
            "git 'stash' pop",
            "git --no-pager stash",
        ] {
            assert_eq!(
                evaluate_tool_call(
                    &config,
                    &request(BUILD_AGENT, source),
                    Path::new("/tmp/project")
                )
                .response
                .decision,
                AgentDecision::Deny,
                "{source}"
            );
        }
        for source in [
            "git diff",
            "git --no-pager diff --stat",
            "git 'diff' --stat",
        ] {
            assert_eq!(
                evaluate_tool_call(
                    &config,
                    &request(BUILD_AGENT, source),
                    Path::new("/tmp/project")
                )
                .response
                .decision,
                AgentDecision::Allow,
                "{source}"
            );
        }
        let config = AgentConfig {
            permission: PermissionConfig {
                command: BTreeMap::from([("*".to_owned(), Action::Deny)]),
                command_patterns: BTreeMap::from([(
                    "git [--no-pager] diff ...".to_owned(),
                    Action::Allow,
                )]),
                ..PermissionConfig::default()
            },
            ..config
        };
        assert_eq!(
            evaluate_tool_call(
                &config,
                &request(BUILD_AGENT, "git --no-pager diff --stat"),
                Path::new("/tmp/project")
            )
            .response
            .decision,
            AgentDecision::Allow
        );
        assert_eq!(
            evaluate_tool_call(
                &config,
                &request(BUILD_AGENT, "git -C elsewhere diff"),
                Path::new("/tmp/project")
            )
            .response
            .decision,
            AgentDecision::Deny
        );
    }

    #[test]
    fn exact_legacy_denial_cannot_be_overridden_by_word_allow() {
        let legacy_rule = "git --no-pager diff --stat";
        let config = AgentConfig {
            accent: None,
            tools: BTreeMap::new(),
            permission: PermissionConfig {
                command: BTreeMap::from([(legacy_rule.to_owned(), Action::Deny)]),
                command_patterns: BTreeMap::from([(
                    "git [--no-pager] diff ...".to_owned(),
                    Action::Allow,
                )]),
                ..PermissionConfig::default()
            },
        };
        assert_eq!(
            evaluate_tool_call(
                &config,
                &request(BUILD_AGENT, "git --no-pager diff --stat"),
                Path::new("/tmp/project")
            )
            .response
            .decision,
            AgentDecision::Deny
        );
    }

    #[test]
    fn word_patterns_cover_dynamic_arguments_with_rest() {
        let config = AgentConfig {
            accent: None,
            tools: BTreeMap::new(),
            permission: PermissionConfig {
                command: BTreeMap::from([("*".to_owned(), Action::Deny)]),
                command_patterns: BTreeMap::from([("printf ...".to_owned(), Action::Allow)]),
                ..PermissionConfig::default()
            },
        };
        for source in [
            "printf \"$VALUE\"",
            "printf %s $VALUE",
            "X=1 printf \"$VALUE\"",
        ] {
            assert_eq!(
                evaluate_tool_call(
                    &config,
                    &request(BUILD_AGENT, source),
                    Path::new("/tmp/project")
                )
                .response
                .decision,
                AgentDecision::Allow,
                "{source}"
            );
        }
    }

    #[test]
    fn word_pattern_optional_words_do_not_require_greedy_matching() {
        let config = AgentConfig {
            accent: None,
            tools: BTreeMap::new(),
            permission: PermissionConfig {
                command: BTreeMap::from([("*".to_owned(), Action::Deny)]),
                command_patterns: BTreeMap::from([("cmd [x] x".to_owned(), Action::Allow)]),
                ..PermissionConfig::default()
            },
        };
        for source in ["cmd x", "cmd x x"] {
            assert_eq!(
                evaluate_tool_call(
                    &config,
                    &request(BUILD_AGENT, source),
                    Path::new("/tmp/project")
                )
                .response
                .decision,
                AgentDecision::Allow,
                "{source}"
            );
        }
        assert_eq!(
            evaluate_tool_call(
                &config,
                &request(BUILD_AGENT, "cmd x x x"),
                Path::new("/tmp/project")
            )
            .response
            .decision,
            AgentDecision::Deny
        );
    }

    #[test]
    fn word_pattern_configuration_decodes_from_toml() {
        let config: AgentPermissionConfig = toml::from_str(
            "[agent.build.permission.command]\n\"*\" = \"allow\"\n[agent.build.permission.command_patterns]\n\"git stash ...\" = \"deny\"\n",
        )
        .expect("word patterns decode alongside legacy globs");
        let build = agent_config(&config, BUILD_AGENT);
        assert_eq!(build.permission.command.get("*"), Some(&Action::Allow));
        assert_eq!(
            build.permission.command_patterns.get("git stash ..."),
            Some(&Action::Deny)
        );
    }

    #[test]
    fn potential_dynamic_blacklist_match_denies_under_allow_fallback() {
        let config = AgentConfig {
            accent: None,
            tools: BTreeMap::new(),
            permission: PermissionConfig {
                command: BTreeMap::from([("*".to_owned(), Action::Allow)]),
                command_patterns: BTreeMap::from([("git stash ...".to_owned(), Action::Deny)]),
                ..PermissionConfig::default()
            },
        };
        for source in [
            "git \"$operation\"",
            "git stash \"$options\"",
            "git diff \"$options\"",
        ] {
            let result = evaluate_tool_call(
                &config,
                &request(BUILD_AGENT, source),
                Path::new("/tmp/project"),
            );
            assert_eq!(
                result.response.decision,
                if source.starts_with("git diff") {
                    AgentDecision::Allow
                } else {
                    AgentDecision::Deny
                },
                "{source}"
            );
        }
    }

    #[test]
    fn denials_that_hold_only_through_uncertainty_are_marked() {
        let config = AgentConfig {
            accent: None,
            tools: BTreeMap::new(),
            permission: PermissionConfig {
                command: BTreeMap::from([("*".to_owned(), Action::Allow)]),
                command_patterns: BTreeMap::from([("git stash ...".to_owned(), Action::Deny)]),
                write: BTreeMap::from([("/etc/**".to_owned(), Action::Deny)]),
                ..PermissionConfig::default()
            },
        };
        let evaluate = |source: &str| {
            evaluate_tool_call(
                &config,
                &request(BUILD_AGENT, source),
                Path::new("/tmp/project"),
            )
            .response
        };
        // Words that depend on runtime values only possibly match the deny rule.
        let possible = evaluate("git \"$operation\"");
        assert_eq!(possible.decision, AgentDecision::Deny);
        assert!(possible.uncertain);
        // `git stash ...` matches whatever the options are: a definite denial.
        let definite = evaluate("git stash \"$options\"");
        assert_eq!(definite.decision, AgentDecision::Deny);
        assert!(!definite.uncertain);
        // Any definite denial keeps the whole program's denial certain.
        let mixed = evaluate("git \"$operation\"; git stash pop");
        assert_eq!(mixed.decision, AgentDecision::Deny);
        assert!(!mixed.uncertain);
        // An exact denied redirection target is definite too.
        let redirect = evaluate("git \"$operation\" > /etc/passwd");
        assert_eq!(redirect.decision, AgentDecision::Deny);
        assert!(!redirect.uncertain);
        // Allowed commands are never marked.
        assert!(!evaluate("git diff").uncertain);
        // A command the analyzer cannot check is denied, and marked uncertain.
        let unanalyzed = evaluate("git \"unterminated");
        assert_eq!(unanalyzed.decision, AgentDecision::Deny);
        assert!(unanalyzed.uncertain);
    }

    #[test]
    fn overlapping_word_denies_win_even_when_allow_is_more_specific() {
        let config = AgentConfig {
            accent: None,
            tools: BTreeMap::new(),
            permission: PermissionConfig {
                command: BTreeMap::from([("*".to_owned(), Action::Allow)]),
                command_patterns: BTreeMap::from([
                    ("cmd dangerous ...".to_owned(), Action::Deny),
                    ("cmd dangerous reviewed ...".to_owned(), Action::Allow),
                ]),
                ..PermissionConfig::default()
            },
        };
        let result = evaluate_tool_call(
            &config,
            &request(BUILD_AGENT, "cmd dangerous reviewed"),
            Path::new("/tmp/project"),
        );
        assert_eq!(result.response.decision, AgentDecision::Deny);
        assert_eq!(result.matched_rule.as_deref(), Some("cmd dangerous ..."));
    }

    #[test]
    fn malformed_word_patterns_fail_closed() {
        for pattern in ["[git] diff", "git ... diff", "git [oops", "git *", "git []"] {
            let config = AgentConfig {
                accent: None,
                tools: BTreeMap::new(),
                permission: PermissionConfig {
                    command: BTreeMap::from([("*".to_owned(), Action::Allow)]),
                    command_patterns: BTreeMap::from([(pattern.to_owned(), Action::Allow)]),
                    ..PermissionConfig::default()
                },
            };
            assert_eq!(
                evaluate_tool_call(
                    &config,
                    &request(BUILD_AGENT, "git diff"),
                    Path::new("/tmp/project")
                )
                .response
                .decision,
                AgentDecision::Deny,
                "{pattern}"
            );
        }
    }

    #[test]
    fn shell_analysis_mismatch_and_incompleteness_fail_closed() {
        let config = agent_config(&default_config(), BUILD_AGENT);
        let mut mismatched = request(BUILD_AGENT, "printf ok");
        let ToolPolicyOperation::Command { analysis, .. } = &mut mismatched.operation else {
            unreachable!();
        };
        analysis.as_mut().unwrap().source = "printf tampered".to_owned();
        assert_eq!(
            evaluate_tool_call(&config, &mismatched, Path::new("/tmp/project"))
                .response
                .decision,
            AgentDecision::Deny
        );

        let dynamic = request(BUILD_AGENT, "\"$cmd\" ok");
        assert_eq!(
            evaluate_tool_call(&config, &dynamic, Path::new("/tmp/project"))
                .response
                .decision,
            AgentDecision::Deny
        );
    }

    #[test]
    fn specificity_prefers_exact_and_longer_patterns() {
        let rules = vec![
            Rule {
                pattern: "git *".to_string(),
                action: Action::Deny,
                specificity: rule_specificity("git *"),
            },
            Rule {
                pattern: "git status".to_string(),
                action: Action::Allow,
                specificity: rule_specificity("git status"),
            },
            Rule {
                pattern: "git status *".to_string(),
                action: Action::Deny,
                specificity: rule_specificity("git status *"),
            },
        ];

        assert_eq!(
            matching_rule("git status", &rules).map(|rule| rule.action),
            Some(Action::Allow)
        );
        assert_eq!(
            matching_rule("git status --short", &rules).map(|rule| rule.action),
            Some(Action::Deny)
        );
    }

    #[test]
    fn default_plan_allows_validation_commands() {
        let config = default_config();
        let plan = agent_config(&config, PLAN_AGENT);

        for command in ["cargo check", "cargo test", "cargo test --workspace"] {
            let result = evaluate_tool_call(
                &plan,
                &request(PLAN_AGENT, command),
                Path::new("/tmp/project"),
            );
            assert_eq!(
                result.response.decision,
                AgentDecision::Allow,
                "{command} should be allowed"
            );
        }
    }

    #[test]
    fn plan_denies_mutable_git_command_in_chain() {
        let config = default_config();
        let plan = agent_config(&config, PLAN_AGENT);
        let result = evaluate_tool_call(
            &plan,
            &request(PLAN_AGENT, "git diff && git commit -m nope"),
            Path::new("/tmp/project"),
        );

        assert_eq!(result.response.decision, AgentDecision::Deny);
        assert_eq!(result.command_part.as_deref(), Some("git commit -m nope"));
    }

    #[test]
    fn plan_denies_allowed_validation_chain_with_mutating_part() {
        let config = default_config();
        let plan = agent_config(&config, PLAN_AGENT);
        let result = evaluate_tool_call(
            &plan,
            &request(PLAN_AGENT, "cargo test && touch generated.txt"),
            Path::new("/tmp/project"),
        );

        assert_eq!(result.response.decision, AgentDecision::Deny);
        assert_eq!(result.command_part.as_deref(), Some("touch generated.txt"));
    }

    #[test]
    fn plan_allows_explicit_shell_rule_even_when_command_may_write() {
        let config = AgentPermissionConfig {
            agent: BTreeMap::from([(
                PLAN_AGENT.to_string(),
                AgentConfig {
                    accent: None,
                    tools: BTreeMap::from([
                        ("shell.run".to_string(), true),
                        ("filesystem.write".to_string(), false),
                        ("filesystem.edit".to_string(), false),
                    ]),
                    permission: PermissionConfig {
                        command: BTreeMap::from([
                            ("*".to_string(), Action::Deny),
                            ("echo *".to_string(), Action::Allow),
                        ]),
                        external_directory: Action::Allow,
                        ..PermissionConfig::default()
                    },
                },
            )]),
        };
        let plan_config = agent_config(&config, PLAN_AGENT);

        let redirected = evaluate_tool_call(
            &plan_config,
            &request(PLAN_AGENT, "echo \"hello\" > test.txt"),
            Path::new("/tmp/project"),
        );
        let plain_echo = evaluate_tool_call(
            &plan_config,
            &request(PLAN_AGENT, "echo hello"),
            Path::new("/tmp/project"),
        );

        assert_eq!(redirected.response.decision, AgentDecision::Deny);
        assert_eq!(plain_echo.response.decision, AgentDecision::Allow);
    }

    #[test]
    fn plan_denies_mutating_shell_command_without_explicit_allow() {
        let config = default_config();
        let plan = agent_config(&config, PLAN_AGENT);

        let denied = evaluate_tool_call(
            &plan,
            &request(PLAN_AGENT, "touch test.txt"),
            Path::new("/tmp/project"),
        );

        assert_eq!(denied.response.decision, AgentDecision::Deny);
        assert_eq!(denied.command_part.as_deref(), Some("touch test.txt"));
    }

    #[test]
    fn build_allows_or_denies_by_specific_rules() {
        let config = AgentPermissionConfig {
            agent: BTreeMap::from([(
                BUILD_AGENT.to_string(),
                AgentConfig {
                    accent: None,
                    tools: BTreeMap::from([("shell.run".to_string(), true)]),
                    permission: PermissionConfig {
                        command: BTreeMap::from([
                            ("*".to_string(), Action::Allow),
                            ("git commit *".to_string(), Action::Deny),
                        ]),
                        external_directory: Action::Allow,
                        ..PermissionConfig::default()
                    },
                },
            )]),
        };
        let build = agent_config(&config, BUILD_AGENT);

        assert_eq!(
            evaluate_tool_call(
                &build,
                &request(BUILD_AGENT, "cargo check"),
                Path::new("/tmp/project")
            )
            .response
            .decision,
            AgentDecision::Allow
        );
        assert_eq!(
            evaluate_tool_call(
                &build,
                &request(BUILD_AGENT, "git commit -m nope"),
                Path::new("/tmp/project")
            )
            .response
            .decision,
            AgentDecision::Deny
        );
    }

    #[test]
    fn external_directory_policy_blocks_outside_paths() {
        let config = AgentConfig {
            accent: None,
            tools: BTreeMap::from([("write".to_string(), true)]),
            permission: PermissionConfig {
                command: BTreeMap::new(),
                external_directory: Action::Deny,
                ..PermissionConfig::default()
            },
        };
        let request = EvaluateToolCallRequest {
            client_profile: None,
            claimed: false,
            session_id: bcode_session_models::SessionId::new(),
            agent_id: BUILD_AGENT.to_string(),
            tool_name: "filesystem.write".to_string(),
            operation: ToolPolicyOperation::Write {
                paths: vec!["../outside.txt".to_string()],
                category: "write".to_string(),
            },
            aliases: vec!["write".to_string()],
            requires_permission: true,
            policy_profile: None,
            cwd: Some("/tmp/project".to_string()),
            authorized_worktree: None,
            effective_config_toml: None,
        };

        let result = evaluate_tool_call(&config, &request, Path::new("/tmp/project"));

        assert_eq!(result.response.decision, AgentDecision::Deny);
    }

    fn path_request(tool_name: &str, path: &str) -> EvaluateToolCallRequest {
        EvaluateToolCallRequest {
            client_profile: None,
            claimed: false,
            session_id: bcode_session_models::SessionId::new(),
            agent_id: BUILD_AGENT.to_string(),
            tool_name: tool_name.to_string(),
            operation: match tool_name {
                "filesystem.write" => ToolPolicyOperation::Write {
                    paths: vec![path.to_string()],
                    category: "write".to_string(),
                },
                "filesystem.edit" => ToolPolicyOperation::Write {
                    paths: vec![path.to_string()],
                    category: "edit".to_string(),
                },
                _ => ToolPolicyOperation::Read {
                    paths: vec![path.to_string()],
                },
            },
            aliases: vec![
                tool_name
                    .split('.')
                    .next_back()
                    .unwrap_or(tool_name)
                    .to_string(),
            ],
            requires_permission: tool_name != "filesystem.read",
            policy_profile: None,
            cwd: Some("/tmp/project".to_string()),
            authorized_worktree: None,
            effective_config_toml: None,
        }
    }

    fn build_with_permission(permission: PermissionConfig) -> AgentConfig {
        AgentConfig {
            accent: None,
            tools: BTreeMap::from([
                ("filesystem.read".to_string(), true),
                ("filesystem.write".to_string(), true),
                ("filesystem.edit".to_string(), true),
            ]),
            permission,
        }
    }

    #[test]
    fn filesystem_write_allow_glob_skips_ask() {
        let config = build_with_permission(PermissionConfig {
            write: BTreeMap::from([("target/**".to_string(), Action::Allow)]),
            ..PermissionConfig::default()
        });

        let result = evaluate_tool_call(
            &config,
            &path_request("filesystem.write", "target/release/out.log"),
            Path::new("/tmp/project"),
        );

        assert_eq!(result.response.decision, AgentDecision::Allow);
        assert_eq!(result.matched_rule.as_deref(), Some("target/**"));
    }

    #[test]
    fn filesystem_write_deny_glob_blocks() {
        let config = build_with_permission(PermissionConfig {
            write: BTreeMap::from([(".ssh/**".to_string(), Action::Deny)]),
            ..PermissionConfig::default()
        });

        let result = evaluate_tool_call(
            &config,
            &path_request("filesystem.write", ".ssh/id_rsa"),
            Path::new("/tmp/project"),
        );

        assert_eq!(result.response.decision, AgentDecision::Deny);
        assert_eq!(result.matched_rule.as_deref(), Some(".ssh/**"));
    }

    #[test]
    fn filesystem_edit_specificity_picks_most_specific_rule() {
        let config = build_with_permission(PermissionConfig {
            edit: BTreeMap::from([
                ("**".to_string(), Action::Ask),
                ("src/**/*.rs".to_string(), Action::Allow),
                ("src/generated/**".to_string(), Action::Deny),
            ]),
            ..PermissionConfig::default()
        });

        let generated = evaluate_tool_call(
            &config,
            &path_request("filesystem.edit", "src/generated/bindings.rs"),
            Path::new("/tmp/project"),
        );
        let regular = evaluate_tool_call(
            &config,
            &path_request("filesystem.edit", "src/main.rs"),
            Path::new("/tmp/project"),
        );
        let other = evaluate_tool_call(
            &config,
            &path_request("filesystem.edit", "README.md"),
            Path::new("/tmp/project"),
        );

        assert_eq!(generated.response.decision, AgentDecision::Deny);
        assert_eq!(generated.matched_rule.as_deref(), Some("src/generated/**"));
        assert_eq!(regular.response.decision, AgentDecision::Allow);
        assert_eq!(regular.matched_rule.as_deref(), Some("src/**/*.rs"));
        assert_eq!(other.response.decision, AgentDecision::Ask);
        assert_eq!(other.matched_rule.as_deref(), Some("**"));
    }

    #[test]
    fn filesystem_read_unmatched_falls_back_to_allow_when_enabled() {
        let config = build_with_permission(PermissionConfig::default());

        let result = evaluate_tool_call(
            &config,
            &path_request("filesystem.read", "README.md"),
            Path::new("/tmp/project"),
        );

        assert_eq!(result.response.decision, AgentDecision::Allow);
        assert!(result.matched_rule.is_none());
    }

    #[test]
    fn filesystem_write_unmatched_falls_back_to_ask_when_enabled() {
        let config = build_with_permission(PermissionConfig::default());

        let result = evaluate_tool_call(
            &config,
            &path_request("filesystem.write", "notes.md"),
            Path::new("/tmp/project"),
        );

        assert_eq!(result.response.decision, AgentDecision::Ask);
        assert!(result.matched_rule.is_none());
    }

    #[test]
    fn filesystem_write_falls_back_to_deny_when_tool_disabled() {
        let config = AgentConfig {
            accent: None,
            tools: BTreeMap::from([("filesystem.write".to_string(), false)]),
            permission: PermissionConfig::default(),
        };

        let result = evaluate_tool_call(
            &config,
            &path_request("filesystem.write", "notes.md"),
            Path::new("/tmp/project"),
        );

        assert_eq!(result.response.decision, AgentDecision::Deny);
    }

    #[test]
    fn metadata_command_tool_uses_declared_argument_and_alias_rules() {
        let config = AgentConfig {
            accent: None,
            tools: BTreeMap::from([("shell.run".to_string(), true)]),
            permission: PermissionConfig {
                command: BTreeMap::from([("cargo check".to_string(), Action::Allow)]),
                ..PermissionConfig::default()
            },
        };
        let request = EvaluateToolCallRequest {
            client_profile: None,
            claimed: false,
            session_id: bcode_session_models::SessionId::new(),
            agent_id: BUILD_AGENT.to_string(),
            tool_name: "custom.exec".to_string(),
            operation: ToolPolicyOperation::Command {
                command: Some("cargo check".to_string()),
                working_directory: None,
                analysis: bcode_shell_command_analysis::analyze(
                    &bcode_shell_command_analysis_models::ShellAnalysisRequest::posix(
                        "cargo check",
                    ),
                )
                .ok(),
                analysis_error: None,
            },
            aliases: vec!["command".to_string()],
            requires_permission: true,
            policy_profile: None,
            cwd: Some("/tmp/project".to_string()),
            authorized_worktree: None,
            effective_config_toml: None,
        };

        let result = evaluate_tool_call(&config, &request, Path::new("/tmp/project"));

        assert_eq!(result.response.decision, AgentDecision::Allow);
        assert_eq!(result.matched_rule.as_deref(), Some("cargo check"));
    }

    #[test]
    fn asked_web_reads_propose_url_and_host_rules_that_then_allow_them() {
        let url = "https://cdn.example/npm/lib@1.0.0/lib.min.js?v=1";
        let request = |config: &AgentConfig| {
            let request = EvaluateToolCallRequest {
                client_profile: None,
                claimed: false,
                session_id: bcode_session_models::SessionId::new(),
                agent_id: BUILD_AGENT.to_string(),
                tool_name: "page_create".to_string(),
                operation: ToolPolicyOperation::Compound {
                    operations: vec![
                        ToolPolicyOperation::Web {
                            url: Some(url.to_string()),
                        },
                        ToolPolicyOperation::Web {
                            url: Some("https://cdn.example/other.css".to_string()),
                        },
                    ],
                },
                aliases: Vec::new(),
                requires_permission: true,
                policy_profile: None,
                cwd: Some("/tmp/project".to_string()),
                authorized_worktree: None,
                effective_config_toml: None,
            };
            evaluate_tool_call(config, &request, Path::new("/tmp/project"))
        };
        let mut config = agent_config(&default_config(), BUILD_AGENT);
        let asked = request(&config);
        assert_eq!(asked.response.decision, AgentDecision::Ask);
        assert_eq!(
            asked.response.resources,
            [url, "https://cdn.example/other.css"]
        );
        let reason = asked.response.reason.clone().unwrap();
        assert!(reason.contains("2 web URLs"), "{reason}");
        let options = &asked.response.remember_options;
        assert_eq!(options.len(), 2);
        assert_eq!(
            options[1]
                .rules
                .iter()
                .map(|rule| rule.pattern.as_str())
                .collect::<Vec<_>>(),
            ["https://cdn.example/*"],
            "one host rule covers both URLs"
        );
        // Remembering exactly the URLs allows exactly them: glob characters in a URL are literal.
        for rule in &options[0].rules {
            config
                .permission
                .web
                .insert(rule.pattern.clone(), Action::Allow);
        }
        assert_eq!(request(&config).response.decision, AgentDecision::Allow);
        let mut other = agent_config(&default_config(), BUILD_AGENT);
        other
            .permission
            .web
            .insert(options[0].rules[0].pattern.clone(), Action::Allow);
        assert_eq!(
            request(&other).response.decision,
            AgentDecision::Ask,
            "one remembered URL never allows the other"
        );
        let mut hosts = agent_config(&default_config(), BUILD_AGENT);
        for rule in &options[1].rules {
            hosts
                .permission
                .web
                .insert(rule.pattern.clone(), Action::Allow);
        }
        assert_eq!(request(&hosts).response.decision, AgentDecision::Allow);
    }

    #[test]
    fn metadata_url_tool_uses_declared_argument_and_web_rules() {
        let config = AgentConfig {
            accent: None,
            tools: BTreeMap::new(),
            permission: PermissionConfig {
                web: BTreeMap::from([("https://example.com/*".to_string(), Action::Allow)]),
                ..PermissionConfig::default()
            },
        };
        let request = EvaluateToolCallRequest {
            client_profile: None,
            claimed: false,
            session_id: bcode_session_models::SessionId::new(),
            agent_id: PLAN_AGENT.to_string(),
            tool_name: "custom.fetch".to_string(),
            operation: ToolPolicyOperation::Web {
                url: Some("https://example.com/docs".to_string()),
            },
            aliases: vec!["web".to_string()],
            requires_permission: false,
            policy_profile: None,
            cwd: Some("/tmp/project".to_string()),
            authorized_worktree: None,
            effective_config_toml: None,
        };

        let result = evaluate_tool_call(&config, &request, Path::new("/tmp/project"));

        assert_eq!(result.response.decision, AgentDecision::Allow);
        assert_eq!(
            result.matched_rule.as_deref(),
            Some("https://example.com/*")
        );
    }

    #[test]
    fn metadata_write_path_tool_uses_declared_argument_and_category_rules() {
        let config = AgentConfig {
            accent: None,
            tools: BTreeMap::from([("write".to_string(), true)]),
            permission: PermissionConfig {
                write: BTreeMap::from([("generated/**".to_string(), Action::Deny)]),
                ..PermissionConfig::default()
            },
        };
        let request = EvaluateToolCallRequest {
            client_profile: None,
            claimed: false,
            session_id: bcode_session_models::SessionId::new(),
            agent_id: BUILD_AGENT.to_string(),
            tool_name: "custom.write".to_string(),
            operation: ToolPolicyOperation::Write {
                paths: vec!["generated/out.rs".to_string()],
                category: "write".to_string(),
            },
            aliases: vec!["write".to_string()],
            requires_permission: true,
            policy_profile: None,
            cwd: Some("/tmp/project".to_string()),
            authorized_worktree: None,
            effective_config_toml: None,
        };

        let result = evaluate_tool_call(&config, &request, Path::new("/tmp/project"));

        assert_eq!(result.response.decision, AgentDecision::Deny);
        assert_eq!(result.matched_rule.as_deref(), Some("generated/**"));
    }

    #[test]
    fn batch_paths_aggregate_rules_independently_of_order() {
        let config = AgentConfig {
            accent: None,
            tools: BTreeMap::new(),
            permission: PermissionConfig {
                edit: BTreeMap::from([
                    ("src/**".to_owned(), Action::Allow),
                    ("review/**".to_owned(), Action::Ask),
                    ("secret/**".to_owned(), Action::Deny),
                ]),
                ..PermissionConfig::default()
            },
        };
        for (paths, expected) in [
            (vec!["src/a", "src/b"], AgentDecision::Allow),
            (vec!["src/a", "review/b"], AgentDecision::Ask),
            (vec!["review/b", "src/a"], AgentDecision::Ask),
            (vec!["src/a", "secret/b"], AgentDecision::Deny),
            (vec!["secret/b", "src/a"], AgentDecision::Deny),
            (vec!["review/a", "secret/b"], AgentDecision::Deny),
            (vec!["../external", "secret/b"], AgentDecision::Deny),
            (vec!["src/a", "unmatched/b"], AgentDecision::Deny),
        ] {
            let request = EvaluateToolCallRequest {
                client_profile: None,
                claimed: false,
                session_id: bcode_session_models::SessionId::new(),
                agent_id: BUILD_AGENT.to_owned(),
                tool_name: "custom.batch".to_owned(),
                operation: ToolPolicyOperation::Write {
                    paths: paths.iter().map(ToString::to_string).collect(),
                    category: "edit".to_owned(),
                },
                aliases: vec!["edit".to_owned()],
                requires_permission: true,
                policy_profile: None,
                cwd: Some("/tmp/project".to_owned()),
                authorized_worktree: None,
                effective_config_toml: None,
            };
            let result = evaluate_tool_call(&config, &request, Path::new("/tmp/project"));
            assert_eq!(result.response.decision, expected, "{paths:?}");
        }
    }

    #[test]
    fn batch_path_categories_preserve_specificity_fallback_and_external_access() {
        let rules = BTreeMap::from([
            ("src/**".to_owned(), Action::Allow),
            ("src/private/**".to_owned(), Action::Deny),
            ("src/private/public.rs".to_owned(), Action::Allow),
            ("../external/**".to_owned(), Action::Allow),
        ]);
        for category in ["read", "write", "edit"] {
            let config = AgentConfig {
                accent: None,
                tools: BTreeMap::from([("custom.batch".to_owned(), true)]),
                permission: PermissionConfig {
                    read: rules.clone(),
                    write: rules.clone(),
                    edit: rules.clone(),
                    external_directory: Action::Allow,
                    ..PermissionConfig::default()
                },
            };
            for (paths, expected, winning_rule) in [
                (
                    vec!["src/a", "src/private/secret.rs"],
                    AgentDecision::Deny,
                    Some("src/private/**"),
                ),
                (
                    vec!["src/private/public.rs", "src/a"],
                    AgentDecision::Allow,
                    Some("src/private/public.rs"),
                ),
                (
                    vec!["src/a", "../external/b"],
                    AgentDecision::Allow,
                    Some("src/**"),
                ),
                (
                    vec!["src/a", "unmatched/b"],
                    if category == "read" {
                        AgentDecision::Allow
                    } else {
                        AgentDecision::Ask
                    },
                    if category == "read" {
                        Some("src/**")
                    } else {
                        None
                    },
                ),
            ] {
                let paths = paths.into_iter().map(str::to_owned).collect();
                let request = EvaluateToolCallRequest {
                    client_profile: None,
                    claimed: false,
                    session_id: bcode_session_models::SessionId::new(),
                    agent_id: BUILD_AGENT.to_owned(),
                    tool_name: "custom.batch".to_owned(),
                    operation: if category == "read" {
                        ToolPolicyOperation::Read { paths }
                    } else {
                        ToolPolicyOperation::Write {
                            paths,
                            category: category.to_owned(),
                        }
                    },
                    aliases: Vec::new(),
                    requires_permission: category != "read",
                    policy_profile: None,
                    cwd: Some("/tmp/project".to_owned()),
                    authorized_worktree: None,
                    effective_config_toml: None,
                };
                let result = evaluate_tool_call(&config, &request, Path::new("/tmp/project"));
                assert_eq!(
                    result.response.decision, expected,
                    "{category}: {:?}",
                    request.operation
                );
                assert_eq!(result.matched_rule.as_deref(), winning_rule);
            }
        }
    }

    #[test]
    fn metadata_edit_category_uses_edit_rules_for_write_paths() {
        let config = AgentConfig {
            accent: None,
            tools: BTreeMap::from([("edit".to_string(), true)]),
            permission: PermissionConfig {
                edit: BTreeMap::from([("src/**".to_string(), Action::Allow)]),
                ..PermissionConfig::default()
            },
        };
        let request = EvaluateToolCallRequest {
            client_profile: None,
            claimed: false,
            session_id: bcode_session_models::SessionId::new(),
            agent_id: BUILD_AGENT.to_string(),
            tool_name: "custom.patch".to_string(),
            operation: ToolPolicyOperation::Write {
                paths: vec!["src/lib.rs".to_string()],
                category: "edit".to_string(),
            },
            aliases: vec!["edit".to_string()],
            requires_permission: true,
            policy_profile: None,
            cwd: Some("/tmp/project".to_string()),
            authorized_worktree: None,
            effective_config_toml: None,
        };

        let result = evaluate_tool_call(&config, &request, Path::new("/tmp/project"));

        assert_eq!(result.response.decision, AgentDecision::Allow);
        assert_eq!(result.matched_rule.as_deref(), Some("src/**"));
    }

    #[test]
    fn a_tool_rule_denies_reads_and_searches_that_no_path_rule_matches() {
        use AgentDecision::{Allow, Deny};
        const READ: &str = "filesystem.read";
        let decide = |tool: &str, read: &[(&str, Action)], rule: Action, operation| {
            let config = AgentConfig {
                accent: None,
                tools: BTreeMap::new(),
                permission: PermissionConfig {
                    read: read
                        .iter()
                        .map(|(pattern, action)| ((*pattern).to_owned(), *action))
                        .collect(),
                    tools: BTreeMap::from([(READ.to_owned(), rule)]),
                    ..PermissionConfig::default()
                },
            };
            let request = EvaluateToolCallRequest {
                client_profile: None,
                claimed: false,
                session_id: bcode_session_models::SessionId::new(),
                agent_id: BUILD_AGENT.to_owned(),
                tool_name: tool.to_owned(),
                requires_permission: false,
                operation,
                aliases: vec![READ.to_owned(), "read".to_owned()],
                policy_profile: None,
                cwd: Some("/tmp/project".to_owned()),
                authorized_worktree: None,
                effective_config_toml: None,
            };
            evaluate_tool_call(&config, &request, Path::new("/tmp/project"))
                .response
                .decision
        };
        for paths in [vec!["src/a".to_owned()], Vec::new()] {
            for operation in [
                ToolPolicyOperation::Read {
                    paths: paths.clone(),
                },
                ToolPolicyOperation::Search {
                    paths: paths.clone(),
                },
            ] {
                // The tool of Bcode, and native ones.
                for tool in [READ, "Read", "read"] {
                    let decide = |read, rule| decide(tool, read, rule, operation.clone());
                    assert_eq!(decide(&[], Action::Deny), Deny, "{tool}: {operation:?}");
                    assert_eq!(decide(&[], Action::Ask), Allow, "{tool}: {operation:?}");
                    let elsewhere = [("docs/**", Action::Allow)];
                    assert_eq!(decide(&elsewhere, Action::Deny), Deny);
                    let here = [("src/**", Action::Allow)];
                    let expected = if paths.is_empty() { Deny } else { Allow };
                    assert_eq!(decide(&here, Action::Deny), expected, "{operation:?}");
                }
            }
        }
    }

    #[test]
    fn a_tool_rule_for_an_alias_only_denies() {
        use Action::{Allow as Allowed, Ask as Asks, Deny as Denied};
        use AgentDecision::{Allow, Ask, Deny};
        const EDIT: [&str; 2] = ["filesystem.edit", "edit"];
        const SEARCH: [&str; 1] = ["web.search"];
        let decide = |tool: &str, aliases: &[&str], rules: &[(&str, Action)]| {
            let config = AgentConfig {
                accent: None,
                tools: BTreeMap::from([("filesystem.edit".to_owned(), true)]),
                permission: PermissionConfig {
                    tools: rules
                        .iter()
                        .map(|(name, action)| ((*name).to_owned(), *action))
                        .collect(),
                    ..PermissionConfig::default()
                },
            };
            let operation = if aliases == SEARCH {
                ToolPolicyOperation::ReadOnly
            } else {
                ToolPolicyOperation::Write {
                    paths: vec!["src/lib.rs".to_owned()],
                    category: "edit".to_owned(),
                }
            };
            let request = EvaluateToolCallRequest {
                client_profile: None,
                claimed: false,
                session_id: bcode_session_models::SessionId::new(),
                agent_id: BUILD_AGENT.to_owned(),
                tool_name: tool.to_owned(),
                requires_permission: aliases == EDIT,
                operation,
                aliases: aliases.iter().map(|&alias| alias.to_owned()).collect(),
                policy_profile: None,
                cwd: Some("/tmp/project".to_owned()),
                authorized_worktree: None,
                effective_config_toml: None,
            };
            evaluate_tool_call(&config, &request, Path::new("/tmp/project"))
                .response
                .decision
        };
        for (tool, aliases, rules, expected) in [
            ("Edit", &EDIT[..], &[("filesystem.edit", Denied)][..], Deny),
            ("Edit", &EDIT, &[("edit", Denied)], Deny),
            ("Edit", &EDIT, &[("filesystem.edit", Allowed)], Ask),
            (
                "Edit",
                &EDIT,
                &[("filesystem.edit", Denied), ("Edit", Asks)],
                Ask,
            ),
            // `edit` is a name of Bcode too, so it does not outweigh the other one.
            (
                "edit",
                &EDIT,
                &[("filesystem.edit", Denied), ("edit", Allowed)],
                Deny,
            ),
            ("edit", &EDIT, &[("edit", Allowed)], Allow),
            // For the tool of Bcode, `filesystem.edit` is its own name.
            (
                "filesystem.edit",
                &EDIT,
                &[("filesystem.edit", Allowed), ("edit", Denied)],
                Allow,
            ),
            ("WebSearch", &SEARCH, &[("web.search", Denied)], Deny),
            ("WebSearch", &SEARCH, &[("web.search", Asks)], Allow),
            (
                "WebSearch",
                &SEARCH,
                &[("web.search", Denied), ("WebSearch", Allowed)],
                Allow,
            ),
            ("web.search", &SEARCH, &[("web.search", Denied)], Deny),
        ] {
            assert_eq!(decide(tool, aliases, rules), expected, "{tool}: {rules:?}");
        }
    }

    #[test]
    fn external_directory_uses_metadata_path_arguments() {
        let config = AgentConfig {
            accent: None,
            tools: BTreeMap::from([("write".to_string(), true)]),
            permission: PermissionConfig {
                external_directory: Action::Deny,
                ..PermissionConfig::default()
            },
        };
        let request = EvaluateToolCallRequest {
            client_profile: None,
            claimed: false,
            session_id: bcode_session_models::SessionId::new(),
            agent_id: BUILD_AGENT.to_string(),
            tool_name: "custom.write".to_string(),
            operation: ToolPolicyOperation::Write {
                paths: vec!["../outside.txt".to_string()],
                category: "write".to_string(),
            },
            aliases: vec!["write".to_string()],
            requires_permission: true,
            policy_profile: None,
            cwd: Some("/tmp/project".to_string()),
            authorized_worktree: None,
            effective_config_toml: None,
        };

        let result = evaluate_tool_call(&config, &request, Path::new("/tmp/project"));

        assert_eq!(result.response.decision, AgentDecision::Deny);
    }

    #[test]
    fn metadata_alias_can_enable_unknown_mutating_tool_fallback() {
        let config = AgentConfig {
            accent: None,
            tools: BTreeMap::from([("custom-category".to_string(), true)]),
            permission: PermissionConfig::default(),
        };
        let request = EvaluateToolCallRequest {
            client_profile: None,
            claimed: false,
            session_id: bcode_session_models::SessionId::new(),
            agent_id: BUILD_AGENT.to_string(),
            tool_name: "custom.side-effect".to_string(),
            operation: ToolPolicyOperation::Mutating,
            aliases: vec!["custom-category".to_string()],
            requires_permission: true,
            policy_profile: None,
            cwd: Some("/tmp/project".to_string()),
            authorized_worktree: None,
            effective_config_toml: None,
        };

        let result = evaluate_tool_call(&config, &request, Path::new("/tmp/project"));

        assert_eq!(result.response.decision, AgentDecision::Ask);
    }

    #[test]
    fn host_confirmed_tools_run_without_a_second_prompt_unless_a_rule_says_otherwise() {
        const TOOL: &str = "app.change";
        let config = |enabled: bool, rule: Option<Action>| AgentConfig {
            accent: None,
            tools: BTreeMap::from([(TOOL.to_string(), enabled)]),
            permission: PermissionConfig {
                tools: rule
                    .map(|rule| (TOOL.to_string(), rule))
                    .into_iter()
                    .collect(),
                ..PermissionConfig::default()
            },
        };
        let decision = |config: &AgentConfig, claimed: bool, requires_permission: bool| {
            let request = EvaluateToolCallRequest {
                client_profile: None,
                claimed,
                session_id: bcode_session_models::SessionId::new(),
                agent_id: BUILD_AGENT.to_string(),
                tool_name: TOOL.to_string(),
                operation: ToolPolicyOperation::Mutating,
                aliases: Vec::new(),
                requires_permission,
                policy_profile: None,
                cwd: Some("/tmp/project".to_string()),
                authorized_worktree: None,
                effective_config_toml: None,
            };
            evaluate_tool_call(config, &request, Path::new("/tmp/project"))
                .response
                .decision
        };
        let enabled = config(true, None);
        assert_eq!(decision(&enabled, true, false), AgentDecision::Allow);
        // An ordinary mutating tool asks, and only an application can confirm for itself.
        assert_eq!(decision(&enabled, true, true), AgentDecision::Ask);
        assert_eq!(decision(&enabled, false, false), AgentDecision::Ask);
        // The person's rules and disabled tools win.
        let ask = config(true, Some(Action::Ask));
        let deny = config(true, Some(Action::Deny));
        assert_eq!(decision(&ask, true, false), AgentDecision::Ask);
        assert_eq!(decision(&deny, true, false), AgentDecision::Deny);
        assert_eq!(
            decision(&config(false, None), true, false),
            AgentDecision::Deny
        );
    }

    #[test]
    fn exact_tool_rules_can_ask_or_deny_read_only_tools() {
        let request = |tool: &str| EvaluateToolCallRequest {
            client_profile: None,
            claimed: false,
            session_id: bcode_session_models::SessionId::new(),
            agent_id: BUILD_AGENT.to_string(),
            tool_name: tool.to_string(),
            operation: ToolPolicyOperation::ReadOnly,
            aliases: Vec::new(),
            requires_permission: false,
            policy_profile: None,
            cwd: Some("/tmp/project".to_string()),
            authorized_worktree: None,
            effective_config_toml: None,
        };
        let config = AgentConfig {
            accent: None,
            tools: BTreeMap::new(),
            permission: PermissionConfig {
                tools: BTreeMap::from([
                    ("review.read".to_string(), Action::Ask),
                    ("review.secret".to_string(), Action::Deny),
                    ("review.listed".to_string(), Action::Allow),
                ]),
                ..PermissionConfig::default()
            },
        };
        let decision = |tool: &str| {
            evaluate_tool_call(&config, &request(tool), Path::new("/tmp/project"))
                .response
                .decision
        };
        assert_eq!(decision("review.read"), AgentDecision::Ask);
        assert_eq!(decision("review.secret"), AgentDecision::Deny);
        assert_eq!(decision("review.listed"), AgentDecision::Allow);
        // Without a rule a read-only tool stays allowed.
        assert_eq!(decision("review.other"), AgentDecision::Allow);
    }

    #[test]
    fn external_directory_short_circuits_before_path_rules() {
        let config = AgentConfig {
            accent: None,
            tools: BTreeMap::from([("filesystem.write".to_string(), true)]),
            permission: PermissionConfig {
                external_directory: Action::Deny,
                write: BTreeMap::from([("**".to_string(), Action::Allow)]),
                ..PermissionConfig::default()
            },
        };

        let result = evaluate_tool_call(
            &config,
            &path_request("filesystem.write", "../outside.txt"),
            Path::new("/tmp/project"),
        );

        assert_eq!(result.response.decision, AgentDecision::Deny);
    }

    #[test]
    fn a_write_that_both_tables_judge_follows_the_stricter_rule() {
        let rules = |rules: &[(&str, Action)]| {
            rules
                .iter()
                .map(|(pattern, action)| ((*pattern).to_string(), *action))
                .collect::<BTreeMap<_, _>>()
        };
        let config = AgentConfig {
            accent: None,
            tools: BTreeMap::from([("filesystem.write".to_string(), true)]),
            permission: PermissionConfig {
                write: rules(&[
                    ("a/**", Action::Allow),
                    ("no-write/**", Action::Deny),
                    ("no-edit/exact", Action::Allow),
                ]),
                edit: rules(&[
                    ("b/**", Action::Allow),
                    ("a/asks", Action::Ask),
                    ("no-edit/**", Action::Deny),
                    ("no-write/exact", Action::Allow),
                ]),
                ..PermissionConfig::default()
            },
        };
        for (path, decision) in [
            ("a/x", AgentDecision::Allow),
            ("b/x", AgentDecision::Allow),
            ("a/asks", AgentDecision::Ask),
            ("no-write/exact", AgentDecision::Deny),
            ("no-edit/exact", AgentDecision::Deny),
            // No rule matches, so the enabled tool asks.
            ("other", AgentDecision::Ask),
        ] {
            let mut request = path_request("filesystem.write", path);
            request.operation = ToolPolicyOperation::Write {
                paths: vec![path.to_string()],
                category: bcode_agent_profile::WRITE_AND_EDIT_CATEGORY.to_string(),
            };
            let response =
                evaluate_tool_call(&config, &request, Path::new("/tmp/project")).response;
            assert_eq!(response.decision, decision, "{path}");
        }
    }

    #[test]
    fn external_directories_named_by_a_compound_follow_the_external_directory_rule() {
        let decide = |action, directory: &str| {
            let config = AgentConfig {
                accent: None,
                tools: BTreeMap::from([("harness.delegate".to_string(), true)]),
                permission: PermissionConfig {
                    external_directory: action,
                    tools: BTreeMap::from([("harness.delegate".to_string(), Action::Allow)]),
                    ..PermissionConfig::default()
                },
            };
            let mut request = path_request("harness.delegate", directory);
            request.operation = ToolPolicyOperation::Compound {
                operations: vec![
                    ToolPolicyOperation::Mutating,
                    ToolPolicyOperation::Read {
                        paths: vec![directory.to_string()],
                    },
                ],
            };
            evaluate_tool_call(&config, &request, Path::new("/tmp/project")).response
        };
        let denied = decide(Action::Deny, "/tmp/other");
        assert_eq!(denied.decision, AgentDecision::Deny);
        assert!(denied.reason.unwrap().contains("/tmp/other"));
        assert_eq!(
            decide(Action::Ask, "/tmp/other").decision,
            AgentDecision::Ask
        );
        assert_eq!(
            decide(Action::Allow, "/tmp/other").decision,
            AgentDecision::Allow
        );
    }
}
