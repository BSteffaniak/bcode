//! `bcode github-agents reply`: the stages of reviews and answers, as the workflows call them.
use super::{
    Ended, Here,
    github::{Gh, GitHub as _, text},
    read, review, write,
};
use crate::{agent::Agents, cli::tell};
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
        /// Claude Code's program.
        #[arg(long, default_value = "claude")]
        claude: PathBuf,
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
    },
}

/// Runs a stage.
pub fn execute(root: &Path, stage: Stage) -> Result<(), String> {
    match stage {
        Stage::Answer {
            job,
            place,
            result,
            claude,
        } => answer(root, job, &place, &result, claude),
        Stage::Admit { job, name } => with_github(|here, _| admit(root, here, job, &name)),
        Stage::Collect { job, plan, place } => with_github(|here, token| match job {
            Kind::Review => {
                let rules = review::Rules::load(root)?;
                review::collect(here, &rules, root, token, &parse(&plan)?, &place)
            }
        }),
        Stage::Post { job, plan, result } => with_github(|here, _| match job {
            Kind::Review => post_review(root, here, &parse(&plan)?, &result),
        }),
    }
}

fn admit(root: &Path, here: &Here<'_>, job: Kind, name: &str) -> Result<(), String> {
    if name.trim().len() < 2 || name.contains(char::is_whitespace) {
        return Err("`name` has to be one word, such as `/bcode`".to_owned());
    }
    let (kind, event) = event()?;
    let plan = match job {
        Kind::Review => {
            let rules = review::Rules::load(root)?;
            review::admit(here, &rules, name, &kind, &event)?
                .map(|plan| Ok::<_, String>((plan.number, json(&plan)?)))
        }
    }
    .transpose()?;
    tell("go", &plan.is_some().to_string())?;
    if let Some((number, plan)) = plan {
        tell("number", &number.to_string())?;
        tell("plan", &plan)?;
        tell("bot", &here.bot)?;
    }
    Ok(())
}

fn answer(
    root: &Path,
    job: Kind,
    place: &Path,
    result: &Path,
    program: PathBuf,
) -> Result<(), String> {
    let agents = |model: Option<String>, minutes: u64, writes| Agents {
        program,
        model,
        time: Duration::from_secs(minutes * 60),
        writes,
    };
    let ended = match job {
        Kind::Review => {
            let rules = review::Rules::load(root)?;
            let agents = agents(rules.model.clone(), rules.minutes, false);
            let found = review::answer(&agents, &rules, place);
            write(result, &found)?;
            found.err()
        }
    };
    // The comment says it. The run itself did what it could.
    if let Some(Ended::Failed(why) | Ended::Spent(why)) = ended {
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
