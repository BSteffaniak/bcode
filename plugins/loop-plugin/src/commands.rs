//! `/loop` and `/goal`: thin launchers for the `loop` and `goal` workflow templates.
//!
//! Each command starts a run through the workflow service, associated with the invoking
//! session and working in its directory, and opens the workflow UI on the new run. The reply
//! also names the run in text, which is what a frontend without the workflow UI shows.
//! `status` reports the session's newest run of the template; `stop` aborts it.

use std::collections::BTreeSet;

use bcode_command::{
    CommandAction, CommandContribution, CommandEffect, CommandExecution, CommandOwner,
    CommandSessionRequirement, CommandSurface, CommandTextFormat, InvokeCommandRequest,
    InvokeCommandResponse, SlashCommandContribution,
};
use bcode_plugin_sdk::application::PluginApplication;
use serde_json::{Map, Value};

use crate::runs::{self, Launch, Workflows};
use crate::templates;

/// The plugin's identity.
pub const PLUGIN_ID: &str = "bcode.loop";
/// `/loop`.
pub const LOOP_COMMAND: &str = "loop";
/// `/goal`.
pub const GOAL_COMMAND: &str = "goal";

const LOOP_USAGE: &str = "usage: /loop <prompt> --until <stop condition> [--max <iterations>] \
                          | /loop status | /loop stop";
const GOAL_USAGE: &str = "usage: /goal <objective> [--until <stop condition>] [--max \
                          <iterations>] [--swarm | --solo] | /goal status | /goal stop";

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
    }
}

/// What a command line asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Start a run with these parameters.
    Start(Value),
    /// Report the session's newest run.
    Status,
    /// Abort the session's newest run.
    Stop,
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

/// Parse `/loop` arguments.
///
/// # Errors
///
/// * A usage message for a missing prompt or stop condition, or an unknown flag.
pub fn parse_loop(arguments: &str) -> Result<Action, String> {
    match arguments.trim() {
        "status" => return Ok(Action::Status),
        "stop" => return Ok(Action::Stop),
        _ => {}
    }
    let (prompt, flags) = split_flags(arguments, &[])?;
    let mut params = Map::new();
    for (flag, value) in flags {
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
    Ok(Action::Start(Value::Object(params)))
}

/// Parse `/goal` arguments.
///
/// # Errors
///
/// * A usage message for a missing objective or an unknown flag.
pub fn parse_goal(arguments: &str) -> Result<Action, String> {
    match arguments.trim() {
        "status" => return Ok(Action::Status),
        "stop" => return Ok(Action::Stop),
        _ => {}
    }
    let (objective, flags) = split_flags(arguments, &["swarm", "solo"])?;
    let mut params = Map::new();
    for (flag, value) in flags {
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
    Ok(Action::Start(Value::Object(params)))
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
    workflows: Workflows<A>,
    template: &'static str,
    action: Action,
    launch: Launch,
) -> Result<Reply, String> {
    match action {
        Action::Start(params) => {
            let started = workflows.start(&launch.request(template, params)).await?;
            Ok(Reply {
                text: format!(
                    "Started {template} run {run}. Its agents work in child sessions of this \
                     one.\nFollow it with `/workflows {run}` or `bcode workflows watch {run}`; \
                     `/{template} status` shows its iterations and `/{template} stop` stops it.",
                    run = started.run_id
                ),
                run: Some(started.run_id.to_string()),
            })
        }
        Action::Status | Action::Stop => {
            let Some(session) = launch.session.as_deref() else {
                return Err(format!(
                    "/{template} {} needs a session; use /workflows to find runs",
                    if action == Action::Status {
                        "status"
                    } else {
                        "stop"
                    }
                ));
            };
            let Some(run) = workflows.latest_for_session(template, session).await? else {
                return Ok(format!("This session has no {template} run.").into());
            };
            if action == Action::Stop {
                workflows
                    .abort(&run.run_id, &format!("stopped with /{template} stop"))
                    .await?;
                return Ok(format!("Stopping {template} run {}.", run.run_id).into());
            }
            let snapshot = workflows.inspect(&run.run_id).await?;
            Ok(runs::describe(&snapshot).into())
        }
    }
}

/// Answer an invocation of `/loop` or `/goal`.
#[must_use]
pub fn respond(request: &InvokeCommandRequest) -> InvokeCommandResponse {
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
            .map(|context| context.working_directory.clone()),
        session: request
            .context
            .as_ref()
            .and_then(|context| context.session_id)
            .map(|session| session.to_string()),
    };
    match runs::block_on(act(Workflows::default_endpoint(), template, action, launch)) {
        Ok(answer) => reply(answer),
        Err(error) => text(format!("/{template}: {error}"), false),
    }
}

/// The parameters of a start, for tests and the command line.
#[must_use]
pub const fn params_of(action: &Action) -> Option<&Value> {
    match action {
        Action::Start(params) => Some(params),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_plugin_sdk::application::{
        PluginApplicationFailure, PluginServiceContext, PluginServiceResponse, PluginServiceSummary,
    };
    use bcode_workflow_plugin_models::{WORKFLOW_PLUGIN_ID, WORKFLOW_SERVICE_INTERFACE_ID};
    use serde_json::json;
    use std::future::{Future, ready};

    /// A daemon whose plugin routing refuses every call, offering `services`.
    struct Daemon {
        services: Vec<PluginServiceSummary>,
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
            _operation: String,
            _payload: Vec<u8>,
        ) -> impl Future<Output = Result<PluginServiceResponse, PluginApplicationFailure>> + Send
        {
            ready(Err(refused()))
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
        }
    }

    #[tokio::test]
    async fn loops_and_goals_name_the_workflow_plugin_when_it_is_disabled() {
        let disabled = || Daemon::offering(&[("bcode.loop", "bcode.command/v1")]);
        for (template, action) in [
            (
                templates::LOOP,
                parse_loop("fix it --until it works").unwrap(),
            ),
            (templates::GOAL, parse_goal("ship it").unwrap()),
            (templates::LOOP, Action::Status),
            (templates::GOAL, Action::Stop),
        ] {
            let error = act(Workflows::over(disabled()), template, action, launch())
                .await
                .expect_err("no workflow service");
            assert_eq!(error, runs::workflow_service_unavailable());
            assert!(error.contains("bcode.workflow"), "{error}");
        }
    }

    #[tokio::test]
    async fn other_routing_failures_are_reported_as_the_daemon_gave_them() {
        let enabled = Daemon::offering(&[(WORKFLOW_PLUGIN_ID, WORKFLOW_SERVICE_INTERFACE_ID)]);
        let error = act(
            Workflows::over(enabled),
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
}
