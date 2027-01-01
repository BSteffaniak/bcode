//! `bcode github-agents reply`: the stages of reviews and answers, as the workflows call them.
use super::{
    Ended, Here,
    github::{Gh, GitHub as _, text},
    mention::{self, Handed},
    read, review, write,
};
use crate::{
    agent::{AgentChoice, Agents, Backend},
    cli::{default_bcode_program, parse_agent, tell},
};
use clap::{Subcommand, ValueEnum};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

/// The job that a stage is of.
#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum Kind {
    /// Reviewing pull requests.
    Review,
    /// Answering those who write to the bot.
    Mention,
}

/// The stages. Each reads what GitHub Actions says about the run from the environment.
#[derive(Debug, Subcommand)]
pub enum Stage {
    /// Decide whether the event is something to do, and say in a comment that it began.
    Admit {
        /// The job.
        job: Kind,
        /// The name that the bot answers to.
        #[arg(long)]
        name: String,
        /// Agent or provider override for this run.
        #[arg(long)]
        agent: Option<String>,
    },
    /// Fetch what the agent works on, with a token that can only read.
    Collect {
        /// The job.
        job: Kind,
        /// What `admit` planned.
        #[arg(long)]
        plan: String,
        /// Directory for it.
        #[arg(long)]
        place: PathBuf,
    },
    /// Have agents do the work. They get no token of GitHub.
    Answer {
        /// The job.
        job: Kind,
        /// The directory that `collect` filled.
        #[arg(long)]
        place: PathBuf,
        /// File for the result.
        #[arg(long)]
        result: PathBuf,
        /// Agent or provider override for this run.
        #[arg(long)]
        agent: Option<String>,
        /// Model override for this run.
        #[arg(long)]
        model: Option<String>,
        /// Claude Code's program.
        #[arg(long, default_value = "claude")]
        claude: PathBuf,
        /// Bcode's program for running Bcode's own agent. Defaults to the running binary.
        #[arg(long)]
        bcode: Option<PathBuf>,
    },
    /// Run the checks of what a mention changed. There must be no secret on this machine.
    Check {
        /// The file with the result.
        #[arg(long)]
        result: PathBuf,
    },
    /// Check the result, then post it and push the changes.
    Post {
        /// The job.
        job: Kind,
        /// What `admit` planned.
        #[arg(long)]
        plan: String,
        /// The file with the result. It is missing when the stage before did not get to its end.
        #[arg(long)]
        result: PathBuf,
        /// What `check` found, as it wrote it.
        #[arg(long, default_value = "")]
        checked: String,
    },
    /// Say at a mention that its run ended without an answer, unless it says already how it ended.
    End {
        /// What `admit` planned.
        #[arg(long)]
        plan: String,
        /// How GitHub says that the jobs between ended.
        #[arg(long)]
        how: String,
    },
}

/// Runs a stage.
pub fn execute(root: &Path, stage: Stage) -> Result<(), String> {
    match stage {
        Stage::Answer {
            job,
            place,
            result,
            agent,
            model,
            claude,
            bcode,
        } => answer(
            root,
            job,
            &place,
            &result,
            agent.as_deref(),
            model.as_deref(),
            &claude,
            bcode,
        ),
        Stage::Check { result } => {
            let rules = mention::Rules::load(root)?;
            let (made, _) = read::<(mention::Made, Option<Ended>)>(&result)?;
            let verdict = mention::check(root, &rules, &made)?;
            println!("{verdict:?}");
            tell("checked", &json(&verdict)?)
        }
        Stage::End { plan, how } => with_github(|here, _| {
            let plan = parse(&plan)?;
            if how == "failure" {
                let why = Ended::Failed("a job ended before it could answer".to_owned());
                mention::fail(here, &plan, &why)
            } else {
                mention::drop_out(here, &plan)
            }
        }),
        Stage::Admit { job, name, agent } => {
            with_github(|here, _| admit(root, here, job, &name, agent.as_deref()))
        }
        Stage::Collect { job, plan, place } => with_github(|here, token| match job {
            Kind::Review => {
                let rules = review::Rules::load(root)?;
                review::collect(here, &rules, root, token, &parse(&plan)?, &place)
            }
            Kind::Mention => {
                let rules = mention::Rules::load(root)?;
                let (kind, event) = event()?;
                let event = (kind.as_str(), &event);
                let plan = parse(&plan)?;
                let go = mention::collect(here, &rules, root, token, &plan, event, &place)?;
                tell("go", &go.to_string())
            }
        }),
        Stage::Post {
            job,
            plan,
            result,
            checked,
        } => with_github(|here, token| match job {
            Kind::Review => post_review(root, here, &parse(&plan)?, &result),
            Kind::Mention => post_mention(root, here, token, &parse(&plan)?, &result, &checked),
        }),
    }
}

fn admit(
    root: &Path,
    here: &Here<'_>,
    job: Kind,
    name: &str,
    agent: Option<&str>,
) -> Result<(), String> {
    if name.trim().len() < 2 || name.contains(char::is_whitespace) {
        return Err("`name` has to be one word, such as `/bcode`".to_owned());
    }
    let (kind, event) = event()?;
    let (choice, plan) = match job {
        Kind::Review => {
            let rules = review::Rules::load(root)?;
            let choice = parse_agent(agent, rules.agent.as_deref())?;
            let plan = review::admit(here, &rules, name, &kind, &event)?
                .map(|plan| Ok::<_, String>((plan.number, json(&plan)?)))
                .transpose()?;
            (choice, plan)
        }
        Kind::Mention => {
            if mention::is_taken(here.github, name, &here.bot)? {
                return Err(format!(
                    "`{name}` is the login of somebody else, who would be notified each time"
                ));
            }
            let rules = mention::Rules::load(root)?;
            let choice = parse_agent(agent, rules.agent.as_deref())?;
            let plan = mention::admit(here, &rules, name, &kind, &event)?
                .map(|plan| Ok::<_, String>((plan.number, json(&plan)?)))
                .transpose()?;
            (choice, plan)
        }
    };
    tell("go", &plan.is_some().to_string())?;
    tell("claude", &AgentChoice::needs_claude(choice).to_string())?;
    if let Some((number, plan)) = plan {
        tell("number", &number.to_string())?;
        tell("plan", &plan)?;
        tell("bot", &here.bot)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn answer(
    root: &Path,
    job: Kind,
    place: &Path,
    result: &Path,
    agent: Option<&str>,
    model_override: Option<&str>,
    claude: &Path,
    bcode: Option<PathBuf>,
) -> Result<(), String> {
    let bcode = bcode.unwrap_or_else(default_bcode_program);
    let build_agents = |job_agent: Option<&str>,
                        job_model: Option<String>,
                        minutes: u64,
                        writes|
     -> Result<Agents, String> {
        let choice = parse_agent(agent, job_agent)?;
        let backend = Backend::resolve(choice, claude.to_path_buf(), bcode.clone(), |name| {
            std::env::var(name).ok()
        })?;
        let model = model_override
            .filter(|model| !model.trim().is_empty())
            .map(str::to_owned)
            .or(job_model);
        Ok(Agents {
            backend,
            model,
            time: Duration::from_secs(minutes * 60),
            writes,
        })
    };
    let ended = match job {
        Kind::Review => {
            let rules = review::Rules::load(root)?;
            let agents = build_agents(
                rules.agent.as_deref(),
                rules.model.clone(),
                rules.minutes,
                false,
            )?;
            let found = review::answer(&agents, &rules, place);
            write(result, &found)?;
            found.err()
        }
        Kind::Mention => {
            let rules = mention::Rules::load(root)?;
            let agents = build_agents(
                rules.agent.as_deref(),
                rules.model.clone(),
                rules.minutes,
                true,
            )?;
            let (made, ended) = mention::answer(&agents, &rules, place);
            let check = !made.patch.is_empty() && !rules.check.is_empty();
            tell("check", &check.to_string())?;
            if check {
                tell("base", &made.base)?;
            }
            write(result, &(&made, &ended))?;
            ended
        }
    };
    // The comment says it. The run itself did what it could.
    if let Some(Ended::Failed(why) | Ended::Spent(why) | Ended::Limit(why)) = ended {
        println!("::warning::{}", super::harmless::line(&why, 500));
    }
    Ok(())
}

const DIED: &str = "the agent's job did not get to its end";

fn post_review(
    root: &Path,
    here: &Here<'_>,
    plan: &review::Plan,
    result: &Path,
) -> Result<(), String> {
    let done = review::Rules::load(root).and_then(|rules| {
        let result = read(result).unwrap_or_else(|_| Err(Ended::Failed(DIED.to_owned())));
        review::post(here, &rules, plan, result)
    });
    done.inspect_err(|error| {
        // Whatever it is, the comment should not go on to say that somebody works on it.
        let _ = review::fail(here, plan, &Ended::Failed(error.clone()));
    })
}

fn post_mention(
    root: &Path,
    here: &Here<'_>,
    token: &str,
    plan: &mention::Plan,
    result: &Path,
    checked: &str,
) -> Result<(), String> {
    let done = mention::Rules::load(root).and_then(|rules| {
        let (made, ended) = match read(result) {
            Ok((made, ended)) => (Some(made), ended),
            Err(_) => (None, Some(Ended::Failed(DIED.to_owned()))),
        };
        let handed = Handed {
            made,
            ended,
            verdict: serde_json::from_str(checked).ok(),
        };
        mention::post(here, &rules, root, token, plan, handed)
    });
    done.inspect_err(|error| {
        let _ = mention::fail(here, plan, &Ended::Failed(error.clone()));
    })
}

fn json(value: &impl serde::Serialize) -> Result<String, String> {
    serde_json::to_string(value).map_err(|error| error.to_string())
}

fn parse<T: DeserializeOwned>(plan: &str) -> Result<T, String> {
    serde_json::from_str(plan).map_err(|error| format!("--plan: {error}"))
}

fn variable(name: &str) -> Result<String, String> {
    std::env::var(name).map_err(|_| format!("{name} is not set, as GitHub Actions does"))
}

/// The event's name, and all that GitHub says about it.
fn event() -> Result<(String, Value), String> {
    let event = read(Path::new(&variable("GITHUB_EVENT_PATH")?))?;
    Ok((variable("GITHUB_EVENT_NAME")?, event))
}

/// Does this with GitHub, as the account of `GH_TOKEN`. `AGENTS_BOT` has its login, if it is known,
/// and `RUNS_TOKEN` a token that may see the workflow's runs, if that is another one.
fn with_github(stage: impl FnOnce(&Here<'_>, &str) -> Result<(), String>) -> Result<(), String> {
    let token = variable("GH_TOKEN")?;
    let github = Gh {
        token: token.clone(),
    };
    let runs = Gh {
        token: std::env::var("RUNS_TOKEN").unwrap_or_else(|_| token.clone()),
    };
    let bot = match std::env::var("AGENTS_BOT") {
        Ok(bot) if !bot.is_empty() => bot,
        _ => text(&github.get("user")?, "login").to_owned(),
    };
    let repository = variable("GITHUB_REPOSITORY")?;
    let run = variable("GITHUB_RUN_ID")?;
    let here = Here {
        github: &github,
        runs: &runs,
        page: format!("https://github.com/{repository}/actions/runs/{run}"),
        repository,
        bot,
        run: run
            .parse()
            .map_err(|error| format!("GITHUB_RUN_ID: {error}"))?,
        now: chrono::Utc::now(),
    };
    stage(&here, &token)
}
