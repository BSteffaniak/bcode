//! `bcode goal`: start a run of the `goal` template from the command line and follow it.

use std::path::PathBuf;

use bcode_plugin_sdk::{StaticCliFuture, StaticCliOutcome, StaticCliRegistration};
use bcode_workflow_models::RunStatus;
use clap::{CommandFactory, FromArgMatches, Parser, ValueEnum};
use serde_json::{Map, Value};

use crate::runs::{self, Launch, Workflows};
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
                  --detach is given; /workflows and `bcode workflows` show it too."
)]
struct GoalArgs {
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
    /// The judgement account; empty selects the daemon's environment credentials.
    #[arg(long, requires = "judge_provider")]
    judge_account: Option<String>,
    /// The completion probability the judgement model must reach, in percent (default 90).
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=100))]
    judge_threshold: Option<u8>,
    /// What an unavailable judgement model means (default withhold).
    #[arg(long, value_enum)]
    judge_failure: Option<JudgeFailure>,
    /// Start the run and print its id without following it.
    #[arg(long)]
    detach: bool,
    /// Print JSON: the started run with --detach, otherwise the finished run's output.
    #[arg(long)]
    json: bool,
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
        let code = run(args).await?;
        if code != 0 {
            std::process::exit(code);
        }
        Ok(StaticCliOutcome::default())
    })
}

/// Start the goal and, unless detached, follow it; the exit code is 0 when the goal was
/// achieved, 1 when it ended otherwise and 2 when it was aborted.
async fn run(args: GoalArgs) -> Result<i32, String> {
    let workspace = match &args.workspace {
        Some(path) => std::path::absolute(path).map_err(|error| error.to_string())?,
        None => std::env::current_dir().map_err(|error| error.to_string())?,
    };
    let launch = Launch {
        workspace: Some(workspace),
        session: args.session.clone(),
    };
    let workflows = Workflows::default_endpoint();
    let started = workflows
        .start(&launch.request(templates::GOAL, args.params()))
        .await?;
    let run = started.run_id;
    if args.detach {
        if args.json {
            println!("{}", serde_json::json!({ "run_id": run }));
        } else {
            println!("started goal run {run}; follow it with `bcode workflows watch {run}`");
        }
        return Ok(0);
    }
    if !args.json {
        eprintln!("goal run {run} started");
    }
    let mut after = None;
    let mut reported = 0;
    let snapshot = loop {
        let response = workflows.watch(&run, after).await?;
        after = Some(response.head_seq);
        let Some(snapshot) = response.snapshot else {
            continue;
        };
        if !args.json {
            let judged = runs::iterations(&snapshot);
            for output in judged.iter().skip(reported) {
                eprintln!("{}", runs::iteration_line(output, args.max_iterations));
            }
            reported = judged.len();
        }
        if snapshot.summary.status != RunStatus::Active {
            break *snapshot;
        }
    };
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "run_id": run,
                "status": snapshot.summary.status,
                "output": snapshot.output,
                "error": snapshot.error,
            }))
            .map_err(|error| error.to_string())?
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
}
