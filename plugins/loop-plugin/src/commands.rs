//! `/loop` and `/goal`: thin launchers for the `loop` and `goal` workflow templates.
//!
//! Each command starts a run through the workflow service, associated with the invoking
//! session and working in its directory, and opens the workflow UI on the new run. The reply
//! also names the run in text, which is what a frontend without the workflow UI shows.
//! `status` reports the session's newest run of the template; `stop` aborts it; `continue`
//! starts a run that carries a finished one forward with more iterations; `/goal answer`
//! answers the question a goal waits on.

use std::collections::BTreeSet;

use bcode_command::{
    CommandAction, CommandContribution, CommandEffect, CommandExecution, CommandOwner,
    CommandSessionRequirement, CommandSurface, CommandTextFormat, InvokeCommandRequest,
    InvokeCommandResponse, SlashCommandContribution,
};
use bcode_plugin_sdk::application::PluginApplication;
use bcode_workflow_models::RunId;
use serde_json::{Map, Value};

use crate::runs::{self, Launch, PreApproval, Workflows};
use crate::templates;

/// The plugin's identity.
pub const PLUGIN_ID: &str = "bcode.loop";
/// `/loop`.
pub const LOOP_COMMAND: &str = "loop";
/// `/goal`.
pub const GOAL_COMMAND: &str = "goal";

const LOOP_USAGE: &str = "usage: /loop <prompt> --until <stop condition> [--max <iterations>] \
                          [--pre-approve <tool,...> | --pre-approve-listed] | /loop status | \
                          /loop stop | /loop continue [<run>] [--max <n>]";
const GOAL_USAGE: &str = "usage: /goal <objective> [--until <stop condition>] [--max \
                          <iterations>] [--swarm | --solo] [--pre-approve <tool,...> | \
                          --pre-approve-listed] | /goal status | /goal stop | /goal continue \
                          [<run>] [--max <n>] | /goal answer <text>";

/// The switch that pre-approves every tool the permission preview lists.
const PRE_APPROVE_LISTED: &str = "pre-approve-listed";

/// Fold a pre-approval flag into `named`/`listed`; `false` when `flag` is not one.
fn pre_approval_flag(flag: &str, value: &str, named: &mut Vec<String>, listed: &mut bool) -> bool {
    match flag {
        "pre-approve" => {
            // Kept even when empty, so a bare `--pre-approve` is refused rather than ignored.
            named.push(value.split_whitespace().collect::<Vec<_>>().join(","));
            true
        }
        PRE_APPROVE_LISTED => {
            *listed = true;
            true
        }
        _ => false,
    }
}

/// The pre-approval `named` and `listed` make, refusing both at once or an empty list.
fn pre_approval(named: &[String], listed: bool, usage: &str) -> Result<PreApproval, String> {
    let choice = PreApproval::from_flags(named, listed);
    if listed && !named.is_empty() {
        return Err(format!(
            "--pre-approve and --pre-approve-listed conflict; {usage}"
        ));
    }
    if !listed && !named.is_empty() && choice == PreApproval::Nothing {
        return Err(format!("--pre-approve needs tool names; {usage}"));
    }
    Ok(choice)
}

/// The commands this plugin contributes.
#[must_use]
pub fn contributions() -> Vec<CommandContribution> {
    vec![
        command(
            LOOP_COMMAND,
            "Loop",
            "Repeat a prompt until a stop condition holds: /loop <prompt> --until <condition>",
        ),
        command(
            GOAL_COMMAND,
            "Goal",
            "Plan an objective into checkpoints and work until it is verified: /goal <objective>",
        ),
    ]
}

fn command(id: &str, title: &str, description: &str) -> CommandContribution {
    CommandContribution {
        id: id.to_owned(),
        title: title.to_owned(),
        description: Some(description.to_owned()),
        category: Some("automation".to_owned()),
        surfaces: BTreeSet::from([CommandSurface::Palette, CommandSurface::Slash]),
        slash: Some(SlashCommandContribution {
            name: id.to_owned(),
            aliases: BTreeSet::new(),
        }),
        arguments: Vec::new(),
        session: CommandSessionRequirement::Optional,
        execution: CommandExecution::Immediate,
        owner: CommandOwner::Plugin {
            plugin_id: PLUGIN_ID.to_owned(),
        },
        action: CommandAction::Plugin {
            plugin_id: PLUGIN_ID.to_owned(),
            command_id: id.to_owned(),
        },
        // Runs started here act with the invoking session's model selection.
        caller_execution: true,
        workspace: bcode_command::CommandWorkspaceRequirement::Required,
    }
}

/// What a command line asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Start a run with these parameters and what the person chose to pre-approve for it.
    Start(Value, PreApproval),
    /// Report the session's newest run.
    Status,
    /// Abort the session's newest run.
    Stop,
    /// Start a run continuing `run` (the session's newest run when `None`) with `max`
    /// iterations (the template's default when `None`).
    Continue {
        /// The run to continue.
        run: Option<String>,
        /// The new run's iteration allowance.
        max: Option<u64>,
    },
    /// Answer the question the session's newest goal waits on.
    Answer(String),
}

/// Leading text, and each flag with its value.
type Flags<'a> = (String, Vec<(&'a str, String)>);

/// Split `arguments` into the leading text and the values of `--flag` options; a flag's value
/// runs to the next flag. Flags in `switches` take no value.
fn split_flags<'a>(arguments: &'a str, switches: &[&str]) -> Result<Flags<'a>, String> {
    let mut text = Vec::new();
    let mut flags: Vec<(&str, Vec<&str>)> = Vec::new();
    for word in arguments.split_whitespace() {
        if let Some(flag) = word.strip_prefix("--") {
            if flag.is_empty() {
                return Err("an empty flag".to_owned());
            }
            flags.push((flag, Vec::new()));
            if switches.contains(&flag) {
                flags.push(("", Vec::new()));
            }
        } else if let Some((_, values)) = flags.last_mut() {
            values.push(word);
        } else {
            text.push(word);
        }
    }
    let mut parsed = Vec::new();
    for (flag, values) in flags {
        if flag.is_empty() {
            text.extend(values);
            continue;
        }
        parsed.push((flag, values.join(" ")));
    }
    Ok((text.join(" "), parsed))
}

fn iterations(value: &str) -> Result<u64, String> {
    value
        .parse::<u64>()
        .ok()
        .filter(|count| (1..=200).contains(count))
        .ok_or_else(|| format!("--max takes a number of iterations from 1 to 200, not {value:?}"))
}

/// Parse the arguments of `continue`: an optional run and `--max`.
fn parse_continue(arguments: &str, usage: &str) -> Result<Action, String> {
    let (run, flags) = split_flags(arguments, &[])?;
    let mut max = None;
    for (flag, value) in flags {
        match flag {
            "max" | "max-iterations" => max = Some(iterations(&value)?),
            _ => return Err(format!("unknown or empty option --{flag}; {usage}")),
        }
    }
    if run.contains(char::is_whitespace) {
        return Err(usage.to_owned());
    }
    Ok(Action::Continue {
        run: (!run.is_empty()).then_some(run),
        max,
    })
}

/// The subcommands both launchers share, or `None` for a start.
fn parse_shared(arguments: &str, usage: &str) -> Option<Result<Action, String>> {
    let arguments = arguments.trim();
    let (first, rest) = arguments
        .split_once(char::is_whitespace)
        .unwrap_or((arguments, ""));
    match (first, rest.trim()) {
        ("status", "") => Some(Ok(Action::Status)),
        ("stop", "") => Some(Ok(Action::Stop)),
        ("continue", rest) => Some(parse_continue(rest, usage)),
        _ => None,
    }
}

/// Parse `/loop` arguments.
///
/// # Errors
///
/// * A message for a missing prompt or stop condition, an unknown or empty option, a `--max`
///   outside 1 to 200, conflicting or empty pre-approval options, or a malformed `continue`.
pub fn parse_loop(arguments: &str) -> Result<Action, String> {
    if let Some(action) = parse_shared(arguments, LOOP_USAGE) {
        return action;
    }
    let (prompt, flags) = split_flags(arguments, &[PRE_APPROVE_LISTED])?;
    let mut params = Map::new();
    let (mut named, mut listed) = (Vec::new(), false);
    for (flag, value) in flags {
        if pre_approval_flag(flag, &value, &mut named, &mut listed) {
            continue;
        }
        match flag {
            "until" if !value.is_empty() => {
                params.insert("stop_condition".into(), value.into());
            }
            "max" | "max-iterations" => {
                params.insert("max_iterations".into(), iterations(&value)?.into());
            }
            _ => return Err(format!("unknown or empty option --{flag}; {LOOP_USAGE}")),
        }
    }
    if prompt.is_empty() || !params.contains_key("stop_condition") {
        return Err(LOOP_USAGE.to_owned());
    }
    params.insert("prompt".into(), prompt.into());
    Ok(Action::Start(
        Value::Object(params),
        pre_approval(&named, listed, LOOP_USAGE)?,
    ))
}

/// Parse `/goal` arguments.
///
/// # Errors
///
/// * A message for a missing objective, an unknown or empty option, a `--max` outside 1 to
///   200, conflicting or empty pre-approval options, `answer` without text, or a malformed
///   `continue`.
pub fn parse_goal(arguments: &str) -> Result<Action, String> {
    if let Some(action) = parse_shared(arguments, GOAL_USAGE) {
        return action;
    }
    if let Some(answer) = arguments.trim().strip_prefix("answer")
        && (answer.is_empty() || answer.starts_with(char::is_whitespace))
    {
        let answer = answer.trim();
        if answer.is_empty() {
            return Err("usage: /goal answer <text>".to_owned());
        }
        return Ok(Action::Answer(answer.to_owned()));
    }
    let (objective, flags) = split_flags(arguments, &["swarm", "solo", PRE_APPROVE_LISTED])?;
    let mut params = Map::new();
    let (mut named, mut listed) = (Vec::new(), false);
    for (flag, value) in flags {
        if pre_approval_flag(flag, &value, &mut named, &mut listed) {
            continue;
        }
        match flag {
            "until" if !value.is_empty() => {
                params.insert("stop_condition".into(), value.into());
            }
            "max" | "max-iterations" => {
                params.insert("max_iterations".into(), iterations(&value)?.into());
            }
            "swarm" | "solo" => {
                params.insert("agents".into(), flag.into());
            }
            _ => return Err(format!("unknown or empty option --{flag}; {GOAL_USAGE}")),
        }
    }
    if objective.is_empty() {
        return Err(GOAL_USAGE.to_owned());
    }
    params.insert("objective".into(), objective.into());
    Ok(Action::Start(
        Value::Object(params),
        pre_approval(&named, listed, GOAL_USAGE)?,
    ))
}

impl Action {
    /// The subcommand's name, for messages.
    const fn name(&self) -> &'static str {
        match self {
            Self::Start(..) => "start",
            Self::Status => "status",
            Self::Stop => "stop",
            Self::Continue { .. } => "continue",
            Self::Answer(_) => "answer",
        }
    }
}

/// What a command answers: text, and the run to open in the workflow UI when it started one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Reply {
    text: String,
    run: Option<String>,
}

impl From<String> for Reply {
    fn from(text: String) -> Self {
        Self { text, run: None }
    }
}

/// Open the workflow UI on `run`.
fn open_run(run: &str) -> CommandEffect {
    CommandEffect::OpenPluginSurface {
        surface_kind: bcode_workflow_plugin_models::SURFACE_KIND.to_owned(),
        instance_id: bcode_workflow_plugin_models::SURFACE_KIND.to_owned(),
        options: serde_json::json!({ bcode_workflow_plugin_models::SURFACE_TARGET_OPTION: run }),
    }
}

fn reply(reply: Reply) -> InvokeCommandResponse {
    let mut response = text(reply.text, true);
    response.effects.extend(reply.run.as_deref().map(open_run));
    response
}

fn text(message: String, success: bool) -> InvokeCommandResponse {
    InvokeCommandResponse {
        success,
        message: Some(message.clone()),
        updated_model: None,
        updated_provider: None,
        updated_thinking: None,
        effects: vec![CommandEffect::AppendText {
            text: message,
            format: CommandTextFormat::PlainText,
        }],
    }
}

async fn act<A: PluginApplication>(
    workflows: &Workflows<A>,
    template: &'static str,
    action: Action,
    launch: Launch,
) -> Result<Reply, String> {
    match action {
        Action::Start(params, choice) => {
            let mut launch = launch;
            let (tools, preview) = workflows.pre_approvals(template, &launch, choice).await?;
            launch.pre_approved_tools.clone_from(&tools);
            let started = workflows.start(&launch.request(template, params)?).await?;
            let mut text = format!(
                "Started {template} run {run}. Its agents work in child sessions of this \
                 one.\nFollow it with `/workflows {run}` or `bcode workflows watch {run}`; \
                 `/{template} status` shows its iterations and `/{template} stop` stops it.",
                run = started.run_id
            );
            for line in started_pre_approval_lines(template, &tools, preview.as_ref()) {
                text.push('\n');
                text.push_str(&line);
            }
            Ok(Reply {
                text,
                run: Some(started.run_id.to_string()),
            })
        }
        Action::Continue {
            run: Some(run),
            max,
        } => continue_run(workflows, template, &RunId::from(run), max, launch).await,
        Action::Status | Action::Stop | Action::Continue { run: None, .. } | Action::Answer(_) => {
            let Some(session) = launch.session.as_deref() else {
                return Err(format!(
                    "/{template} {} needs a session; use /workflows to find runs",
                    action.name()
                ));
            };
            let Some(run) = workflows.latest_for_session(template, session).await? else {
                return Ok(format!("This session has no {template} run.").into());
            };
            match action {
                Action::Stop => {
                    workflows
                        .abort(&run.run_id, &format!("stopped with /{template} stop"))
                        .await?;
                    Ok(format!("Stopping {template} run {}.", run.run_id).into())
                }
                Action::Continue { max, .. } => {
                    continue_run(workflows, template, &run.run_id, max, launch).await
                }
                Action::Answer(answer) => {
                    workflows.answer(&run.run_id, &answer).await?;
                    Ok(Reply {
                        text: format!(
                            "Answered {template} run {run}; it plans again with your answer.",
                            run = run.run_id
                        ),
                        run: Some(run.run_id.to_string()),
                    })
                }
                _ => {
                    let snapshot = workflows.inspect(&run.run_id).await?;
                    Ok(runs::describe(&snapshot).into())
                }
            }
        }
    }
}

/// What a started run's reply says about pre-approvals: the tools pre-approved, or the
/// permission preview and how to relaunch with its tools pre-approved.
fn started_pre_approval_lines(
    template: &str,
    tools: &[String],
    preview: Option<&bcode_workflow_plugin_models::approvals::ApprovalPreview>,
) -> Vec<String> {
    if !tools.is_empty() {
        return vec![format!(
            "Pre-approved for this run's agents: {}.",
            tools.join(", ")
        )];
    }
    match preview {
        Some(preview) if !preview.tools().is_empty() => {
            let relaunch = format!(
                "`/{template} stop`, then start it again with `--pre-approve-listed` (or \
                 `--pre-approve {}`)",
                preview.tools().join(",")
            );
            preview.lines(Some(&relaunch))
        }
        _ => Vec::new(),
    }
}

async fn continue_run<A: PluginApplication>(
    workflows: &Workflows<A>,
    template: &'static str,
    run: &RunId,
    max: Option<u64>,
    launch: Launch,
) -> Result<Reply, String> {
    let started = workflows.continue_run(template, run, max, &launch).await?;
    let new = &started.run_id;
    let outcome = if started.existing {
        let limit = max.map(|max| format!("--max {max}"));
        runs::already_continued(&format!("/{template}"), run, new, limit.as_deref())
    } else {
        format!("Started {template} run {new}, continuing run {run}.")
    };
    Ok(Reply {
        text: format!(
            "{outcome}\nFollow it with `/workflows {new}` or `bcode workflows watch {new}`; \
             `/{template} status` shows its iterations."
        ),
        run: Some(started.run_id.to_string()),
    })
}

/// Answer an invocation of `/loop` or `/goal`.
#[must_use]
pub async fn respond(request: &InvokeCommandRequest) -> InvokeCommandResponse {
    let arguments = request.args.get("arguments").map_or("", String::as_str);
    let (template, parsed) = match request.command_id.as_str() {
        LOOP_COMMAND => (templates::LOOP, parse_loop(arguments)),
        GOAL_COMMAND => (templates::GOAL, parse_goal(arguments)),
        other => return text(format!("unknown loop command {other}"), false),
    };
    let action = match parsed {
        Ok(action) => action,
        Err(usage) => return text(usage, false),
    };
    let launch = Launch {
        workspace: request
            .context
            .as_ref()
            .map(bcode_command::CommandInvocationContext::working_directory),
        session: request
            .context
            .as_ref()
            .and_then(|context| context.session_id)
            .map(|session| session.to_string()),
        pre_approved_tools: Vec::new(),
        execution: request
            .context
            .as_ref()
            .and_then(bcode_command::CommandInvocationContext::caller_execution)
            .into(),
    };
    match act(&Workflows::default_endpoint(), template, action, launch).await {
        Ok(answer) => reply(answer),
        Err(error) => text(format!("/{template}: {error}"), false),
    }
}

/// The parameters of a start; `None` for any other action.
#[must_use]
pub const fn params_of(action: &Action) -> Option<&Value> {
    match action {
        Action::Start(params, _) => Some(params),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_plugin_sdk::application::{
        PluginApplicationFailure, PluginServiceContext, PluginServiceResponse, PluginServiceSummary,
    };
    use bcode_workflow_plugin_models::WORKFLOW_PLUGIN_ID;
    use bcode_workflow_plugin_models::contract::{self, client as endpoint};
    use bcode_workflow_plugin_models::workflow::contract::TypedServiceEndpoint;
    use serde_json::json;
    use std::future::{Future, ready};

    /// A daemon offering `services`. With a `run`, its workflow service lists that run, answers
    /// inspections with it, and records signals and starts; otherwise routing refuses every
    /// call.
    struct Daemon {
        services: Vec<PluginServiceSummary>,
        run: Option<Value>,
        /// A start finds that its idempotency key already named a run.
        already_started: bool,
        calls: std::sync::Mutex<Vec<(String, Value)>>,
    }

    impl Daemon {
        fn offering(services: &[(&str, &str)]) -> Self {
            Self {
                services: services
                    .iter()
                    .map(|(plugin_id, interface_id)| PluginServiceSummary {
                        plugin_id: (*plugin_id).to_owned(),
                        interface_id: (*interface_id).to_owned(),
                        name: None,
                        description: None,
                    })
                    .collect(),
                run: None,
                already_started: false,
                calls: std::sync::Mutex::default(),
            }
        }

        /// A daemon whose workflow service holds `run`, a run snapshot.
        fn serving(run: Value) -> Self {
            Self {
                run: Some(run),
                ..Self::offering(&[(WORKFLOW_PLUGIN_ID, contract::INTERFACE_ID.as_str())])
            }
        }

        fn calls(&self) -> Vec<(String, Value)> {
            self.calls.lock().unwrap().clone()
        }

        /// Record `E`'s request frame as its JSON request and answer `answer` in `E`'s response
        /// frame.
        fn answer<E: TypedServiceEndpoint>(&self, payload: &[u8], answer: Value) -> Vec<u8>
        where
            E::Request: serde::de::DeserializeOwned,
            E::Response: serde::Serialize + serde::de::DeserializeOwned,
        {
            let call = bcode_plugin_sdk::decode_endpoint_request_payload::<E>(payload)
                .expect("a request frame");
            let request = serde_json::to_value(&call).expect("a JSON request");
            self.calls
                .lock()
                .unwrap()
                .push((E::OPERATION.as_str().to_owned(), request["request"].clone()));
            let response: E::Response = serde_json::from_value(answer).expect("a response");
            bcode_plugin_sdk::endpoint_response::<E>(&response).payload
        }

        fn serve(&self, operation: &str, payload: &[u8]) -> PluginServiceResponse {
            let run = self.run.clone().unwrap_or_default();
            let payload = match operation {
                op if op == contract::OP_LIST_RUNS.as_str() => self
                    .answer::<endpoint::ListRunsEndpoint>(
                        payload,
                        json!({ "revision": "1", "list": { "runs": [run["summary"]] } }),
                    ),
                op if op == contract::OP_INSPECT_RUN.as_str() => {
                    self.answer::<endpoint::InspectRunEndpoint>(payload, run)
                }
                op if op == contract::OP_SIGNAL.as_str() => self
                    .answer::<endpoint::SignalEndpoint>(
                        payload,
                        json!({ "delivery": "delivered" }),
                    ),
                op if op == contract::OP_START_RUN.as_str() => {
                    let answer = json!({ "run_id": "run-2", "existing": self.already_started });
                    self.answer::<endpoint::StartRunEndpoint>(payload, answer)
                }
                op if op == contract::OP_PREVIEW_APPROVALS.as_str() => {
                    self.answer::<endpoint::PreviewApprovalsEndpoint>(
                        payload,
                        json!({
                            "agents": [{
                                "steps": ["planning/plan", "work/implement"],
                                "tools": [{
                                    "tool": "shell.run",
                                    "likelihood": "asks",
                                    "reason": "asks before shell commands no rule allows",
                                }],
                            }],
                        }),
                    )
                }
                other => panic!("unexpected operation {other}"),
            };
            PluginServiceResponse {
                payload,
                error: None,
            }
        }
    }

    fn refused() -> PluginApplicationFailure {
        PluginApplicationFailure {
            code: "plugin_error".to_owned(),
            message: "plugin operation failed".to_owned(),
        }
    }

    impl PluginApplication for Daemon {
        fn list_plugin_services(
            &self,
        ) -> impl Future<Output = Result<Vec<PluginServiceSummary>, PluginApplicationFailure>> + Send
        {
            ready(Ok(self.services.clone()))
        }

        fn list_plugin_contributions(
            &self,
        ) -> impl Future<
            Output = Result<bcode_plugin_sdk::PluginContributions, PluginApplicationFailure>,
        > + Send {
            ready(Err(refused()))
        }

        fn invoke_plugin_service(
            &self,
            _plugin_id: String,
            _interface_id: String,
            operation: String,
            payload: Vec<u8>,
        ) -> impl Future<Output = Result<PluginServiceResponse, PluginApplicationFailure>> + Send
        {
            ready(if self.run.is_some() {
                Ok(self.serve(&operation, &payload))
            } else {
                Err(refused())
            })
        }

        fn call_plugin_service(
            &self,
            _interface_id: String,
            _operation: String,
            _payload: Vec<u8>,
        ) -> impl Future<Output = Result<PluginServiceResponse, PluginApplicationFailure>> + Send
        {
            ready(Err(refused()))
        }

        fn invoke_plugin_service_contextual(
            &self,
            _context: PluginServiceContext,
            _plugin_id: String,
            _interface_id: String,
            _operation: String,
            _payload: Vec<u8>,
        ) -> impl Future<Output = Result<PluginServiceResponse, PluginApplicationFailure>> + Send
        {
            ready(Err(refused()))
        }

        fn cancel_plugin_service_invocation(
            &self,
            _invocation_id: String,
        ) -> impl Future<Output = Result<bool, PluginApplicationFailure>> + Send {
            ready(Err(refused()))
        }

        fn publish_plugin_event(
            &self,
            _topic: String,
            _payload: Vec<u8>,
        ) -> impl Future<Output = Result<usize, PluginApplicationFailure>> + Send {
            ready(Err(refused()))
        }

        fn send_plugin_invocation_input(
            &self,
            _session_id: bcode_session_models::SessionId,
            _input: bcode_tool::ToolInvocationInput,
        ) -> impl Future<Output = Result<(), PluginApplicationFailure>> + Send {
            ready(Err(refused()))
        }
    }

    fn launch() -> Launch {
        Launch {
            workspace: Some(std::path::PathBuf::from("/work")),
            session: Some("session-1".to_owned()),
            pre_approved_tools: Vec::new(),
            execution: crate::runs::LaunchExecution::Daemon,
        }
    }

    #[test]
    fn pre_approval_flags_parse_without_touching_the_parameters() {
        let action = parse_goal("ship it --pre-approve shell.run,filesystem.write --solo").unwrap();
        assert_eq!(
            action,
            Action::Start(
                json!({ "objective": "ship it", "agents": "solo" }),
                PreApproval::Named(vec!["shell.run".into(), "filesystem.write".into()]),
            )
        );
        let action = parse_loop("fix it --pre-approve-listed --until it works").unwrap();
        assert_eq!(
            action,
            Action::Start(
                json!({ "prompt": "fix it", "stop_condition": "it works" }),
                PreApproval::Listed,
            )
        );
        assert!(matches!(
            parse_goal("ship it").unwrap(),
            Action::Start(_, PreApproval::Nothing)
        ));
        assert!(parse_goal("ship it --pre-approve-listed --pre-approve shell.run").is_err());
        assert!(parse_goal("ship it --pre-approve").is_err());
    }

    #[tokio::test]
    async fn a_goal_pre_approves_only_what_was_chosen_and_shows_the_preview_otherwise() {
        let started = |daemon: &Daemon| {
            daemon
                .calls()
                .into_iter()
                .find(|(operation, _)| operation == contract::OP_START_RUN.as_str())
                .map(|(_, request)| request)
                .expect("a start")
        };

        // Nothing chosen: nothing pre-approved, and the reply shows what will ask and how to
        // relaunch with it pre-approved.
        let workflows = Workflows::over(Daemon::serving(waiting_goal()));
        let reply = act(
            &workflows,
            templates::GOAL,
            parse_goal("ship it").unwrap(),
            launch(),
        )
        .await
        .expect("started");
        let request = started(workflows.application());
        assert_eq!(request["pre_approved_tools"], json!([]), "{request}");
        assert!(reply.text.contains("shell.run (asks"), "{}", reply.text);
        assert!(
            reply.text.contains("--pre-approve-listed"),
            "{}",
            reply.text
        );

        // The listed tools, when chosen.
        let workflows = Workflows::over(Daemon::serving(waiting_goal()));
        let reply = act(
            &workflows,
            templates::GOAL,
            parse_goal("ship it --pre-approve-listed").unwrap(),
            launch(),
        )
        .await
        .expect("started");
        assert_eq!(
            started(workflows.application())["pre_approved_tools"],
            json!(["shell.run"])
        );
        assert!(
            reply
                .text
                .contains("Pre-approved for this run's agents: shell.run.")
        );

        // Exactly the named tools, without reading the preview.
        let workflows = Workflows::over(Daemon::serving(waiting_goal()));
        act(
            &workflows,
            templates::GOAL,
            parse_goal("ship it --pre-approve web.fetch").unwrap(),
            launch(),
        )
        .await
        .expect("started");
        assert_eq!(
            started(workflows.application())["pre_approved_tools"],
            json!(["web.fetch"])
        );
        assert!(
            workflows
                .application()
                .calls()
                .iter()
                .all(|(operation, _)| operation != contract::OP_PREVIEW_APPROVALS.as_str())
        );
    }

    #[tokio::test]
    async fn loops_and_goals_name_the_workflow_plugin_when_it_is_disabled() {
        let disabled = || Daemon::offering(&[("bcode.loop", "commands/v1")]);
        for (template, action) in [
            (
                templates::LOOP,
                parse_loop("fix it --until it works").unwrap(),
            ),
            (templates::GOAL, parse_goal("ship it").unwrap()),
            (templates::LOOP, Action::Status),
            (templates::GOAL, Action::Stop),
        ] {
            let error = act(&Workflows::over(disabled()), template, action, launch())
                .await
                .expect_err("no workflow service");
            assert_eq!(error, runs::workflow_service_unavailable());
            assert!(error.contains("bcode.workflow"), "{error}");
        }
    }

    #[tokio::test]
    async fn other_routing_failures_are_reported_as_the_daemon_gave_them() {
        let enabled = Daemon::offering(&[(WORKFLOW_PLUGIN_ID, contract::INTERFACE_ID.as_str())]);
        let error = act(
            &Workflows::over(enabled),
            templates::LOOP,
            parse_loop("fix it --until it works").unwrap(),
            launch(),
        )
        .await
        .expect_err("routing refused");
        assert_eq!(
            error,
            "the workflow service is unreachable: plugin operation failed (plugin_error)"
        );
    }

    fn recipe() -> Box<bcode_session_models::SubmissionExecutionDescriptor> {
        Box::new(bcode_session_models::SubmissionExecutionDescriptor {
            version: 2,
            provider: "bcode.openai-compatible".into(),
            model: "gpt-6.3-astra".into(),
            reasoning: None,
            model_profile: Some("astra".into()),
            auth_profile: Some("openai".into()),
            config_identity: "0".repeat(64),
            account_reference: None,
            startup_selection: None,
            recovery_recipe: None,
        })
    }

    #[test]
    fn loops_and_goals_ask_the_host_for_the_callers_model_selection() {
        assert!(
            contributions()
                .iter()
                .all(|command| command.caller_execution)
        );
    }

    #[test]
    fn runs_act_with_the_callers_selection_or_refuse_to_start_without_it() {
        let launch = |caller| Launch {
            execution: runs::LaunchExecution::from(caller),
            ..launch()
        };
        let request = launch(Some(bcode_command::CallerExecution::Recipe {
            recipe: recipe(),
        }))
        .request(templates::GOAL, json!({ "objective": "ship it" }))
        .expect("a recorded selection starts");
        assert_eq!(
            request.execution_recipe().unwrap().map(Box::new),
            Some(recipe())
        );
        let error = launch(Some(bcode_command::CallerExecution::Unavailable {
            reason: "it reads XAI_API_KEY from the shell".into(),
        }))
        .request(templates::GOAL, json!({ "objective": "ship it" }))
        .expect_err("an unrecordable selection never falls back to the daemon's");
        assert!(error.contains("XAI_API_KEY"), "{error}");
        let request = launch(None)
            .request(templates::GOAL, json!({ "objective": "ship it" }))
            .expect("a host without its own selection uses the daemon's");
        assert_eq!(request.execution_recipe, None);
    }

    #[test]
    fn loop_arguments_need_a_prompt_and_a_stop_condition() {
        let action = parse_loop("fix the flaky test --until cargo test passes --max 4").unwrap();
        assert_eq!(
            params_of(&action),
            Some(&json!({
                "prompt": "fix the flaky test",
                "stop_condition": "cargo test passes",
                "max_iterations": 4,
            }))
        );
        assert_eq!(parse_loop(" status ").unwrap(), Action::Status);
        assert_eq!(parse_loop("stop").unwrap(), Action::Stop);
        assert!(parse_loop("fix it").is_err());
        assert!(parse_loop("--until done").is_err());
        assert!(parse_loop("fix --until done --max 0").is_err());
        assert!(parse_loop("fix --until done --sideways").is_err());
    }

    #[test]
    fn a_started_run_opens_the_workflow_ui_on_it_after_its_text() {
        let response = reply(Reply {
            text: "Started loop run run-1.".to_owned(),
            run: Some("run-1".to_owned()),
        });
        assert!(response.success);
        assert_eq!(
            response.effects,
            vec![
                CommandEffect::AppendText {
                    text: "Started loop run run-1.".to_owned(),
                    format: CommandTextFormat::PlainText,
                },
                CommandEffect::OpenPluginSurface {
                    surface_kind: "workflows".to_owned(),
                    instance_id: "workflows".to_owned(),
                    options: json!({ "target": "run-1" }),
                },
            ]
        );
        let status = reply("This session has no loop run.".to_owned().into());
        assert_eq!(status.effects.len(), 1);
    }

    #[test]
    fn goal_arguments_take_an_objective_and_options() {
        let action = parse_goal("ship the parser --swarm --until all tests pass").unwrap();
        assert_eq!(
            params_of(&action),
            Some(&json!({
                "objective": "ship the parser",
                "agents": "swarm",
                "stop_condition": "all tests pass",
            }))
        );
        let action = parse_goal("--solo tidy the docs").unwrap();
        assert_eq!(
            params_of(&action).unwrap()["objective"],
            json!("tidy the docs")
        );
        assert!(parse_goal("").is_err());
        assert_eq!(parse_goal("status").unwrap(), Action::Status);
    }

    /// A goal run of `session-1` waiting on its planner's question.
    fn waiting_goal() -> Value {
        json!({
            "summary": {
                "run_id": "run-1",
                "definition": { "name": "goal", "hash": "h" },
                "status": "active",
                "created_at": 1,
                "open_gates": 1,
                "session": "session-1",
            },
            "graph": { "run_id": "run-1", "seq": 3, "nodes": [], "edges": [], "clusters": [] },
            "tree": { "run_id": "run-1", "seq": 3 },
            "gates": [{
                "task": 7,
                "step_key": "planning[0]/clarify",
                "key": { "signal": "clarification", "key": "planning[0]/clarify" },
                "kind": "input",
                "prompt": "Which database should the cache use?",
            }],
        })
    }

    #[tokio::test]
    async fn an_answer_reaches_the_gate_the_goal_waits_on() {
        let daemon = Daemon::serving(waiting_goal());
        let workflows = Workflows::over(daemon);
        let reply = act(
            &workflows,
            templates::GOAL,
            parse_goal("answer  SQLite, with WAL ").unwrap(),
            launch(),
        )
        .await
        .expect("answered");
        assert_eq!(reply.run.as_deref(), Some("run-1"));
        let workflows_calls = workflows_calls(&workflows);
        let (_, signal) = workflows_calls
            .iter()
            .find(|(operation, _)| operation == contract::OP_SIGNAL.as_str())
            .expect("a signal");
        assert_eq!(
            signal,
            &json!({
                "target": {
                    "run": "run-1",
                    "task": { "by": "task", "value": 7 },
                    "key": { "signal": "clarification", "key": "planning[0]/clarify" },
                },
                "value": { "answer": "SQLite, with WAL" },
            })
        );
    }

    fn workflows_calls(workflows: &Workflows<Daemon>) -> Vec<(String, Value)> {
        workflows.application().calls()
    }

    #[tokio::test]
    async fn status_shows_the_question_a_goal_waits_on() {
        let reply = act(
            &Workflows::over(Daemon::serving(waiting_goal())),
            templates::GOAL,
            Action::Status,
            launch(),
        )
        .await
        .expect("status");
        assert!(
            reply
                .text
                .contains("waiting for your answer: Which database should the cache use?"),
            "{}",
            reply.text
        );
        assert!(reply.text.contains("/goal answer <text>"), "{}", reply.text);
    }

    #[tokio::test]
    async fn a_waiting_goal_is_not_continued_and_a_loop_does_not_continue_a_goal() {
        let workflows = Workflows::over(Daemon::serving(waiting_goal()));
        let error = act(
            &workflows,
            templates::GOAL,
            parse_goal("continue --max 3").unwrap(),
            launch(),
        )
        .await
        .expect_err("still waiting");
        assert!(error.contains("waiting for your answer"), "{error}");
        let error = act(
            &workflows,
            templates::LOOP,
            parse_loop("continue run-1").unwrap(),
            launch(),
        )
        .await
        .expect_err("not a loop");
        assert!(error.contains("not a loop run"), "{error}");
        assert!(
            workflows_calls(&workflows)
                .iter()
                .all(|(operation, _)| operation != contract::OP_START_RUN.as_str()),
            "nothing started"
        );
    }

    /// A loop run of `session-1` that was aborted.
    fn ended_loop() -> Value {
        json!({
            "summary": {
                "run_id": "run-1",
                "definition": { "name": "loop", "hash": "h" },
                "status": "aborted",
                "created_at": 1,
                "session": "session-1",
            },
            "graph": { "run_id": "run-1", "seq": 3, "nodes": [], "edges": [], "clusters": [] },
            "tree": { "run_id": "run-1", "seq": 3 },
            "tasks": [{
                "record": {
                    "run_id": "run-1",
                    "id": 0,
                    "kind": "sequence",
                    "version": 1,
                    "input": { "scope": { "params": {
                        "prompt": "fix it",
                        "stop_condition": "it works",
                    } } },
                    "state": { "status": "sleeping", "checkpoint": {} },
                    "created_at": 0,
                    "revision": 1,
                },
            }],
        })
    }

    #[tokio::test]
    async fn continuing_says_whether_the_run_and_its_new_limit_are_new() {
        let continued = |already_started, arguments| async move {
            let workflows = Workflows::over(Daemon {
                already_started,
                ..Daemon::serving(ended_loop())
            });
            let action = parse_loop(arguments).unwrap();
            let reply = act(&workflows, templates::LOOP, action, launch())
                .await
                .expect("continued");
            assert_eq!(reply.run.as_deref(), Some("run-2"));
            reply.text
        };

        let text = continued(false, "continue run-1 --max 5").await;
        assert!(
            text.starts_with("Started loop run run-2, continuing run run-1."),
            "{text}"
        );
        assert!(!text.contains("--max"), "{text}");

        let text = continued(true, "continue run-1 --max 5").await;
        assert!(
            text.starts_with("Run run-2 already continues run run-1; no new run was started."),
            "{text}"
        );
        assert!(!text.contains("Started"), "{text}");
        assert!(text.contains("`--max 5` did not change it"), "{text}");
        assert!(text.contains("`/loop continue run-2 --max 5`"), "{text}");

        let text = continued(true, "continue run-1").await;
        assert!(text.contains("already continues"), "{text}");
        assert!(!text.contains("limit"), "{text}");
    }

    #[test]
    fn continue_and_answer_parse() {
        assert_eq!(
            parse_goal("continue --max 5").unwrap(),
            Action::Continue {
                run: None,
                max: Some(5)
            }
        );
        assert_eq!(
            parse_loop("continue run-9").unwrap(),
            Action::Continue {
                run: Some("run-9".to_owned()),
                max: None
            }
        );
        assert!(parse_goal("continue a b").is_err());
        assert!(parse_goal("continue --max 0").is_err());
        assert!(parse_goal("answer").is_err());
        assert_eq!(
            parse_goal("answer yes").unwrap(),
            Action::Answer("yes".to_owned())
        );
        assert!(
            params_of(&parse_goal("answering machines for the office").unwrap()).is_some(),
            "an objective that merely starts with the word is a start"
        );
        assert!(params_of(&parse_goal("continued fractions").unwrap()).is_some());
    }
}
