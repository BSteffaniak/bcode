//! `bcode goal`: start a run of the `goal` template from the command line and follow it,
//! continue a finished goal run, or answer the question a goal waits on.

use std::collections::BTreeSet;
use std::path::PathBuf;

use bcode_plugin_sdk::{StaticCliFuture, StaticCliOutcome, StaticCliRegistration};
use bcode_workflow_models::{RunId, RunStatus, TaskId};
use bcode_workflow_plugin_models::StartRunResponse;
use bcode_workflow_plugin_models::person::session_requests;
use bcode_workflow_plugin_models::ui::{
    BlockedChange, BlockedSteps, PersonRequest, RunSnapshot, blocked_lines, unblocked_line,
};
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use serde_json::{Map, Value};

use crate::continuation;
use crate::runs::{self, Launch, LaunchExecution, PreApproval, Workflows};
use crate::templates;

/// How the working agent may delegate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Agents {
    Auto,
    Solo,
    Swarm,
}

/// What an unavailable judgement model means.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum JudgeFailure {
    Withhold,
    Agent,
    Fail,
}

/// `bcode goal` arguments.
#[derive(Debug, Parser)]
#[command(
    name = "goal",
    about = "Plan an objective into checkpoints and work on it until it is verified",
    long_about = "Start a run of the `goal` workflow template: an agent plans the objective \
                  into checkpoints and a stop condition, working agents iterate with a \
                  read-only evaluator and the loop judge after each iteration, and a final \
                  agent verifies the result. The run is followed until it ends unless \
                  --detach is given; /workflows and `bcode workflows` show it too. When the \
                  planner needs you, the goal waits for `bcode goal answer`.",
    args_conflicts_with_subcommands = true,
    subcommand_negates_reqs = true
)]
struct GoalArgs {
    #[command(subcommand)]
    command: Option<GoalCommand>,
    /// What to achieve.
    #[arg(required = true, num_args = 1.., value_name = "OBJECTIVE")]
    objective: Vec<String>,
    /// Use this stop condition instead of the one the planner derives.
    #[arg(long, value_name = "CONDITION")]
    stop_condition: Option<String>,
    /// Extra instructions for planning and implementation.
    #[arg(long)]
    guidance: Option<String>,
    /// Most working iterations (default 20).
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=200))]
    max_iterations: Option<u64>,
    /// Consecutive iterations without progress before stopping (default 3).
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    max_stalled: Option<u64>,
    /// Whether the working agent may delegate to parallel agents.
    #[arg(long, value_enum)]
    agents: Option<Agents>,
    /// The session to associate the run with; its agents start as its children.
    #[arg(long)]
    session: Option<String>,
    /// The directory the run works in (default: the current directory).
    #[arg(long)]
    workspace: Option<PathBuf>,
    /// Require this judgement provider plugin to confirm completion.
    #[arg(long, requires = "judge_model")]
    judge_provider: Option<String>,
    /// The judgement model.
    #[arg(long, requires = "judge_provider")]
    judge_model: Option<String>,
    /// The judgement account (default: the daemon's environment credentials).
    #[arg(long, requires = "judge_provider")]
    judge_account: Option<String>,
    /// The completion probability the judgement model must reach, in percent (default 90).
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=100))]
    judge_threshold: Option<u8>,
    /// What an unavailable judgement model means (default withhold).
    #[arg(long, value_enum)]
    judge_failure: Option<JudgeFailure>,
    /// Pre-approve these exact tools for this run's agent turns only: they do not ask where
    /// the agent policy would ask. Denials still apply. Repeat or separate with commas.
    #[arg(
        long = "pre-approve",
        value_name = "TOOL[,TOOL]",
        conflicts_with = "pre_approve_listed"
    )]
    pre_approve: Vec<String>,
    /// Pre-approve every tool the permission preview lists for this run.
    #[arg(long)]
    pre_approve_listed: bool,
    #[command(flatten)]
    follow: Follow,
}

/// How a started run is reported.
#[derive(Debug, Clone, Copy, Args)]
struct Follow {
    /// Start the run and print its id without following it.
    #[arg(long)]
    detach: bool,
    /// Print JSON: the started run with --detach, otherwise the finished run's output.
    #[arg(long)]
    json: bool,
}

/// What `bcode goal` does besides starting a goal.
#[derive(Debug, Subcommand)]
enum GoalCommand {
    /// Start a run that continues a finished goal run with more iterations, carrying its
    /// plan, checkpoints, evidence and session forward.
    Continue {
        /// The goal run to continue.
        run: String,
        /// Iterations the new run may take (default 20).
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..=200))]
        max_iterations: Option<u64>,
        #[command(flatten)]
        follow: Follow,
    },
    /// Answer the question a goal run waits on; the goal plans again with the answer.
    Answer {
        /// The waiting goal run.
        run: String,
        /// The answer.
        #[arg(required = true, num_args = 1.., value_name = "ANSWER")]
        answer: Vec<String>,
    },
}

impl GoalArgs {
    fn params(&self) -> Value {
        let mut params = Map::new();
        params.insert("objective".into(), self.objective.join(" ").into());
        if let Some(stop) = &self.stop_condition {
            params.insert("stop_condition".into(), stop.clone().into());
        }
        if let Some(guidance) = &self.guidance {
            params.insert("guidance".into(), guidance.clone().into());
        }
        if let Some(max) = self.max_iterations {
            params.insert("max_iterations".into(), max.into());
        }
        if let Some(max) = self.max_stalled {
            params.insert("max_stalled".into(), max.into());
        }
        if let Some(agents) = self.agents {
            let name = match agents {
                Agents::Auto => "auto",
                Agents::Solo => "solo",
                Agents::Swarm => "swarm",
            };
            params.insert("agents".into(), name.into());
        }
        let mut judgement = Map::new();
        if let Some(provider) = &self.judge_provider {
            judgement.insert("provider_plugin_id".into(), provider.clone().into());
        }
        if let Some(model) = &self.judge_model {
            judgement.insert("model_id".into(), model.clone().into());
        }
        if let Some(account) = &self.judge_account {
            judgement.insert("auth_profile".into(), account.clone().into());
        }
        if let Some(threshold) = self.judge_threshold {
            judgement.insert("threshold_percent".into(), threshold.into());
        }
        if let Some(failure) = self.judge_failure {
            let name = match failure {
                JudgeFailure::Withhold => "withhold",
                JudgeFailure::Agent => "agent",
                JudgeFailure::Fail => "fail",
            };
            judgement.insert("on_failure".into(), name.into());
        }
        if !judgement.is_empty() {
            params.insert("judgement".into(), Value::Object(judgement));
        }
        Value::Object(params)
    }
}

/// The plugin-owned `bcode goal` command.
#[must_use]
pub fn registration() -> StaticCliRegistration {
    StaticCliRegistration {
        requires_daemon: |_| true,
        command: GoalArgs::command,
        invoke,
        invoke_with_execution: None,
    }
}

fn invoke(matches: clap::ArgMatches) -> StaticCliFuture {
    Box::pin(async move {
        let args = GoalArgs::from_arg_matches(&matches).map_err(|error| error.to_string())?;
        let code = match args.command {
            Some(command) => subcommand(command).await?,
            None => run(args).await?,
        };
        if code != 0 {
            std::process::exit(code);
        }
        Ok(StaticCliOutcome::default())
    })
}

/// Run a subcommand; its exit code as [`follow`]'s, or 0 for an answer.
async fn subcommand(command: GoalCommand) -> Result<i32, String> {
    let workflows = Workflows::default_endpoint();
    match command {
        GoalCommand::Continue {
            run,
            max_iterations,
            follow: options,
        } => {
            let workspace = std::env::current_dir().map_err(|error| error.to_string())?;
            let launch = Launch {
                workspace: Some(workspace),
                session: None,
                // A continuation does not inherit pre-approvals: they are chosen per launch.
                pre_approved_tools: Vec::new(),
                execution: client_execution().await?,
            };
            let started = workflows
                .continue_run(
                    templates::GOAL,
                    &RunId::from(run.clone()),
                    max_iterations,
                    &launch,
                )
                .await?;
            let existing = started
                .existing
                .then(|| already_continued(&RunId::from(run.clone()), &started, max_iterations));
            if !options.json && !options.detach {
                eprintln!(
                    "{}",
                    existing.clone().unwrap_or_else(|| format!(
                        "goal run {} continues run {run}",
                        started.run_id
                    ))
                );
            }
            // An existing run has its own limit, not the one asked for here.
            let limit = max_iterations.filter(|_| existing.is_none());
            follow(&workflows, started.run_id, options, limit, existing).await
        }
        GoalCommand::Answer { run, answer } => {
            workflows
                .answer(&RunId::from(run.clone()), &answer.join(" "))
                .await?;
            println!("answered goal run {run}; it plans again with your answer");
            Ok(0)
        }
    }
}

/// Start the goal and, unless detached, follow it; the exit code is 0 when the goal was
/// achieved, 1 when it ended otherwise and 2 when it was aborted.
async fn run(args: GoalArgs) -> Result<i32, String> {
    let workspace = match &args.workspace {
        Some(path) => std::path::absolute(path).map_err(|error| error.to_string())?,
        None => std::env::current_dir().map_err(|error| error.to_string())?,
    };
    let mut launch = Launch {
        workspace: Some(workspace),
        session: args.session.clone(),
        pre_approved_tools: Vec::new(),
        execution: client_execution().await?,
    };
    let workflows = Workflows::default_endpoint();
    let choice = PreApproval::from_flags(&args.pre_approve, args.pre_approve_listed);
    let (tools, preview) = workflows
        .pre_approvals(templates::GOAL, &launch, choice)
        .await?;
    if !args.follow.json {
        for line in pre_approval_lines(&tools, preview.as_ref()) {
            eprintln!("{line}");
        }
    }
    launch.pre_approved_tools = tools;
    let started = workflows
        .start(&launch.request(templates::GOAL, args.params())?)
        .await?;
    if !args.follow.json && !args.follow.detach {
        eprintln!("goal run {} started", started.run_id);
    }
    follow(
        &workflows,
        started.run_id,
        args.follow,
        args.max_iterations,
        None,
    )
    .await
}

/// That `run` already had the continuation `started` names, and what became of the limit.
fn already_continued(run: &RunId, started: &StartRunResponse, limit: Option<u64>) -> String {
    let limit = limit.map(|max| format!("--max-iterations {max}"));
    runs::already_continued("bcode goal", run, &started.run_id, limit.as_deref())
}

/// What `--detach` prints for `run`. `existing` says that nothing started, and why.
fn detached(run: &RunId, json: bool, existing: Option<&str>) -> String {
    match (json, existing) {
        (true, None) => serde_json::json!({ "run_id": run }).to_string(),
        (true, Some(_)) => serde_json::json!({ "run_id": run, "existing": true }).to_string(),
        (false, None) => {
            format!("started goal run {run}; follow it with `bcode workflows watch {run}`")
        }
        (false, Some(existing)) => {
            format!("{existing}\nFollow it with `bcode workflows watch {run}`.")
        }
    }
}

/// What `bcode goal` says about pre-approvals before starting: the chosen tools, or the
/// permission preview with the flags that pre-approve its tools when nothing was chosen.
fn pre_approval_lines(
    tools: &[String],
    preview: Option<&bcode_workflow_plugin_models::approvals::ApprovalPreview>,
) -> Vec<String> {
    if !tools.is_empty() {
        return vec![format!("pre-approved for this run: {}", tools.join(", "))];
    }
    match preview {
        Some(preview) if !preview.tools().is_empty() => {
            let relaunch = format!(
                "add --pre-approve-listed (or --pre-approve {})",
                preview.tools().join(",")
            );
            preview.lines(Some(&relaunch))
        }
        _ => Vec::new(),
    }
}

/// This process's model selection, read off the async runtime: it reads configuration
/// files and the selected credential's metadata.
async fn client_execution() -> Result<LaunchExecution, String> {
    tokio::task::spawn_blocking(LaunchExecution::current)
        .await
        .map_err(|error| format!("the model selection was not read: {error}"))
}

/// The questions in `snapshot` not yet printed, as lines telling how to answer them.
fn new_questions(snapshot: &RunSnapshot, asked: &mut BTreeSet<TaskId>) -> Vec<String> {
    snapshot
        .gates
        .iter()
        .filter(|gate| gate.key.signal == continuation::CLARIFICATION_SIGNAL)
        .filter(|gate| asked.insert(gate.task))
        .map(|gate| {
            format!(
                "the planner asks: {}\nanswer with `bcode goal answer {run} <answer>`",
                gate.prompt.as_deref().unwrap_or("(no question given)"),
                run = snapshot.summary.run_id
            )
        })
        .collect()
}

/// A blocked step's session's pending requests, as the inbox names them; none when they
/// cannot be read (the report then points at `bcode inbox`).
async fn pending_requests(workflows: &Workflows, session: &str) -> Vec<PersonRequest> {
    let client = workflows.application();
    let permissions = client.list_permissions().await.unwrap_or_default();
    let questions = client
        .list_pending_tool_exchanges()
        .await
        .unwrap_or_default();
    session_requests(session, &permissions, &questions)
}

/// The lines reporting what changed in `snapshot`'s steps blocked on a person: each newly
/// blocked step with the commands that resolve what it waits on (read with `requests`), and
/// each step that continues.
async fn blocked_report<F, Fut>(
    blocked: &mut BlockedSteps,
    snapshot: &RunSnapshot,
    requests: F,
) -> Vec<String>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Vec<PersonRequest>>,
{
    let mut lines = Vec::new();
    for change in blocked.update(snapshot) {
        match change {
            BlockedChange::Blocked {
                step,
                wait,
                session,
                ..
            } => {
                let pending = match session {
                    Some(session) => requests(session).await,
                    None => Vec::new(),
                };
                lines.extend(blocked_lines(&step, wait, &pending));
            }
            BlockedChange::Unblocked { step, .. } => lines.push(unblocked_line(&step)),
        }
    }
    lines
}

/// Report the started `run` and, unless detached, follow it until it ends; the exit code is 0
/// when the goal was achieved, 1 when it ended otherwise and 2 when it was aborted. `existing`
/// says that `run` is not a new one, and why.
async fn follow(
    workflows: &Workflows,
    run: RunId,
    options: Follow,
    max_iterations: Option<u64>,
    existing: Option<String>,
) -> Result<i32, String> {
    if options.detach {
        println!("{}", detached(&run, options.json, existing.as_deref()));
        return Ok(0);
    }
    let mut after = None;
    let mut reported = 0;
    let mut asked = BTreeSet::new();
    let mut blocked = BlockedSteps::default();
    let snapshot = loop {
        let response = workflows.watch(&run, after).await?;
        after = Some(response.head_seq);
        let Some(snapshot) = response.snapshot else {
            continue;
        };
        if !options.json {
            for question in new_questions(&snapshot, &mut asked) {
                eprintln!("{question}");
            }
            let report = blocked_report(&mut blocked, &snapshot, |session| async move {
                pending_requests(workflows, &session).await
            })
            .await;
            for line in report {
                eprintln!("{line}");
            }
            let judged = runs::iterations(&snapshot);
            for output in judged.iter().skip(reported) {
                eprintln!("{}", runs::iteration_line(output, max_iterations));
            }
            reported = judged.len();
        }
        if snapshot.summary.status != RunStatus::Active {
            break *snapshot;
        }
    };
    if options.json {
        let mut report = serde_json::json!({
            "run_id": run,
            "status": snapshot.summary.status,
            "output": snapshot.output,
            "error": snapshot.error,
        });
        if existing.is_some() {
            report["existing"] = Value::Bool(true);
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|error| error.to_string())?
        );
    } else {
        println!("{}", runs::describe(&snapshot));
    }
    Ok(match snapshot.summary.status {
        RunStatus::Aborted => 2,
        _ if runs::succeeded(&snapshot) => 0,
        _ => 1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn arguments_become_template_parameters() {
        let matches = (registration().command)()
            .try_get_matches_from([
                "goal",
                "ship",
                "the",
                "parser",
                "--max-iterations",
                "5",
                "--agents",
                "swarm",
                "--judge-provider",
                "bcode.jev",
                "--judge-model",
                "judge-1",
                "--judge-failure",
                "agent",
            ])
            .expect("parse");
        let args = GoalArgs::from_arg_matches(&matches).expect("args");
        assert_eq!(
            args.params(),
            json!({
                "objective": "ship the parser",
                "max_iterations": 5,
                "agents": "swarm",
                "judgement": {
                    "provider_plugin_id": "bcode.jev",
                    "model_id": "judge-1",
                    "on_failure": "agent",
                },
            })
        );
        assert!(
            (registration().command)()
                .try_get_matches_from(["goal"])
                .is_err(),
            "an objective is required"
        );
    }

    #[test]
    fn continue_and_answer_are_subcommands() {
        let parse = |args: &[&str]| {
            (registration().command)()
                .try_get_matches_from(args)
                .map(|matches| GoalArgs::from_arg_matches(&matches).expect("args"))
        };
        let args = parse(&[
            "goal",
            "continue",
            "run-1",
            "--max-iterations",
            "4",
            "--detach",
        ])
        .expect("continue");
        let Some(GoalCommand::Continue {
            run,
            max_iterations,
            follow,
        }) = args.command
        else {
            panic!("not a continue: {:?}", args.command);
        };
        assert_eq!(run, "run-1");
        assert_eq!(max_iterations, Some(4));
        assert!(follow.detach);
        let args = parse(&["goal", "answer", "run-1", "use", "SQLite"]).expect("answer");
        let Some(GoalCommand::Answer { run, answer }) = args.command else {
            panic!("not an answer: {:?}", args.command);
        };
        assert_eq!(
            (run.as_str(), answer.join(" ").as_str()),
            ("run-1", "use SQLite")
        );
        assert!(
            parse(&["goal", "answer", "run-1"]).is_err(),
            "an answer is required"
        );
        assert!(parse(&["goal", "continue"]).is_err(), "a run is required");
        let args = parse(&["goal", "ship", "it"]).expect("a start");
        assert!(args.command.is_none());
        assert_eq!(args.objective, ["ship", "it"]);
    }

    #[test]
    fn a_continuation_that_already_exists_is_not_reported_as_started() {
        let started = StartRunResponse {
            run_id: RunId::from("run-2"),
            existing: true,
        };
        let existing = already_continued(&RunId::from("run-1"), &started, Some(5));
        let text = detached(&started.run_id, false, Some(&existing));
        assert!(
            text.starts_with("Run run-2 already continues run run-1; no new run was started."),
            "{text}"
        );
        assert!(
            text.contains("`--max-iterations 5` did not change it"),
            "{text}"
        );
        assert!(
            text.contains("`bcode goal continue run-2 --max-iterations 5`"),
            "{text}"
        );
        assert_eq!(
            serde_json::from_str::<Value>(&detached(&started.run_id, true, Some(&existing)))
                .unwrap(),
            json!({ "run_id": "run-2", "existing": true })
        );
        assert!(detached(&started.run_id, false, None).starts_with("started goal run run-2"));
    }

    /// A goal run whose agent step `work/implement` (session `s-1`) waits for `wait`.
    fn goal_run(wait: Option<&str>) -> RunSnapshot {
        let mut task = json!({
            "record": {
                "run_id": "run-1",
                "id": 3,
                "kind": "agent",
                "version": 1,
                "step_key": "work/implement",
                "input": null,
                "state": { "status": "sleeping", "checkpoint": {} },
                "created_at": 0,
                "revision": 1,
            },
            "child_session": "s-1",
        });
        if let Some(wait) = wait {
            task["waiting_on"] = json!(wait);
        }
        serde_json::from_value(json!({
            "summary": {
                "run_id": "run-1",
                "definition": { "name": "goal", "hash": "h" },
                "status": "active",
                "created_at": 0,
            },
            "graph": { "run_id": "run-1", "seq": 1, "nodes": [], "edges": [], "clusters": [] },
            "tree": { "run_id": "run-1", "seq": 1, "root": null },
            "tasks": [task],
        }))
        .expect("a run snapshot")
    }

    #[tokio::test]
    async fn following_a_goal_reports_a_step_blocked_on_a_person_and_when_it_continues() {
        use bcode_workflow_plugin_models::ui::PersonRequestKind;

        let requests = |session: String| async move {
            vec![PersonRequest {
                id: "perm:p-1".into(),
                source_id: "p-1".into(),
                kind: PersonRequestKind::Permission,
                session_id: session,
                summary: "workflow.spawn: review".into(),
                can_remember: false,
                commands: vec![
                    "bcode inbox approve perm:p-1".into(),
                    "bcode inbox deny perm:p-1".into(),
                    "bcode inbox open perm:p-1 --run".into(),
                ],
            }]
        };
        let mut blocked = BlockedSteps::default();
        assert_eq!(
            blocked_report(&mut blocked, &goal_run(None), requests).await,
            Vec::<String>::new()
        );
        let report = blocked_report(&mut blocked, &goal_run(Some("permission")), requests).await;
        assert_eq!(
            report,
            [
                "⚠ work/implement needs approval: workflow.spawn: review",
                "  $ bcode inbox approve perm:p-1",
                "  $ bcode inbox deny perm:p-1",
            ]
        );
        assert_eq!(
            blocked_report(&mut blocked, &goal_run(Some("permission")), requests).await,
            Vec::<String>::new(),
            "reported once while it lasts"
        );
        assert_eq!(
            blocked_report(&mut blocked, &goal_run(None), requests).await,
            ["work/implement continues: nothing waits on a person any more"]
        );
    }
}
