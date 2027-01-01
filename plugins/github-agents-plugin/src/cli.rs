//! `bcode github-agents`: getting a repository ready, and the stages of a run, as the workflow calls
//! them.
use crate::{
    agent::{AgentChoice, Agents, Backend},
    finish::{self, Verified},
    git::git,
    init::{self, Changes, SignIn},
    job::{Job, Part},
    plan::{self, Selection},
    reply::cli::{Stage, execute as reply},
    seal::Readers,
    work::{State, Work},
};
use bcode_plugin_sdk::{StaticCliFuture, StaticCliOutcome, StaticCliRegistration};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use std::{
    io::Write as _,
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Debug, Parser)]
#[command(
    name = "github-agents",
    about = "Many agents at once in GitHub workflows, one for each part of a repository"
)]
struct Cli {
    #[command(subcommand)]
    command: Operation,
}

#[derive(Debug, Subcommand)]
enum Operation {
    /// Get repositories ready: add the workflows they lack and choose what their agents sign in with.
    ///
    /// Run it again at any time to see the sign-ins and to change them.
    Init {
        /// The repositories, as OWNER/REPOSITORY [default: the one of this directory]. A sign-in is
        /// asked for once and used for all of them.
        repositories: Vec<String>,
        /// Jobs to have a workflow for. Without this it is each bundled one, and `review` and
        /// `mention`, which start by themselves, only after asking.
        #[arg(long, value_delimiter = ',')]
        jobs: Vec<String>,
        /// What a line has to begin with to be a request to the bot, such as `/bcode`.
        #[arg(long, default_value = "/bcode")]
        name: String,
        /// Sign in with this, replacing only its own secret, without the list. May be repeated.
        #[arg(long, value_enum)]
        sign_in: Vec<SignIn>,
        /// Sign out of this. May be repeated.
        #[arg(long, value_enum)]
        sign_out: Vec<SignIn>,
    },
    /// Select the parts to work on and spread them over runners.
    Plan {
        /// The job: a file in `.github/agents`, or `readme`, `rustdoc`, `security` or `tests`.
        job: String,
        /// Only these packages, separated by commas.
        #[arg(long, value_delimiter = ',', conflicts_with = "all")]
        parts: Vec<String>,
        /// Every package, not only those that changed since the job's last run.
        #[arg(long)]
        all: bool,
        /// Agent or provider override for this run.
        #[arg(long)]
        agent: Option<String>,
        /// Runners to use at most.
        #[arg(long, default_value_t = 10)]
        runners: usize,
        /// Packages for one runner on average. One may get more, as they are spread by size, and
        /// all may when the runners do not suffice.
        #[arg(long, default_value_t = 8)]
        per_runner: usize,
    },
    /// Run the agents of one runner. They change nothing outside of the reports.
    Work {
        /// The job.
        job: String,
        /// This runner's packages, as `plan` wrote them.
        #[arg(long)]
        parts: String,
        /// Directory for the reports.
        #[arg(long)]
        reports: PathBuf,
        /// Agents to run at once.
        #[arg(long, default_value_t = 4)]
        at_once: usize,
        /// Agent or provider to use (`claude`, `bcode`, `openai`, `openrouter`, `xai`,
        /// `opencode-go`).
        #[arg(long)]
        agent: Option<String>,
        /// Model to use.
        #[arg(long)]
        model: Option<String>,
        /// What to observe besides, for this run.
        #[arg(long, default_value = "")]
        guidance: String,
        /// File with the SSH public keys of those who may read what a confidential job finds and does
        /// not fix. It is encrypted for them with `age`. Without this the reports say it openly.
        #[arg(long)]
        readers: Option<PathBuf>,
        /// Claude Code's program.
        #[arg(long, default_value = "claude")]
        claude: PathBuf,
        /// Bcode's program for running Bcode's own agent. Defaults to the running binary.
        #[arg(long)]
        bcode: Option<PathBuf>,
    },
    /// Commit the changes and run the job's check of the whole repository.
    ///
    /// If it fails, the commit before them is checked out to run it again, which discards uncommitted
    /// changes to tracked files.
    Verify {
        /// The job.
        job: String,
        /// Directory with the reports.
        #[arg(long)]
        reports: PathBuf,
    },
    /// Review pull requests and answer mentions: the stages of these two workflows.
    Reply {
        #[command(subcommand)]
        stage: Stage,
    },
    /// Commit the changes, push them to a new branch and open a pull request.
    Finish {
        /// The job.
        job: String,
        /// Directory with the reports.
        #[arg(long)]
        reports: PathBuf,
        /// The repository, as OWNER/REPOSITORY.
        #[arg(long, env = "GITHUB_REPOSITORY")]
        repository: String,
        /// The workflow run that has the reports.
        #[arg(long, env = "GITHUB_RUN_ID", default_value = "")]
        run: String,
        /// Name of the new branch.
        #[arg(long)]
        branch: String,
        /// What `verify` found, as it wrote it.
        #[arg(long)]
        verified: Option<String>,
        /// What `plan` gave the runners, to notice the parts of those that ended early.
        #[arg(long)]
        planned: Option<String>,
        /// Whether a user picked the parts, so that the next run does not take the others as done.
        #[arg(long, action = clap::ArgAction::Set, default_value_t = false)]
        picked: bool,
    },
}

/// What `finish` is told of the run.
struct Run<'run> {
    reports: &'run Path,
    verified: Option<&'run str>,
    planned: Option<&'run str>,
    picked: bool,
    id: &'run str,
}

/// The command contribution for statically linked hosts.
#[must_use]
pub fn registration() -> StaticCliRegistration {
    StaticCliRegistration {
        requires_daemon: |_| false,
        command: Cli::command,
        invoke,
        invoke_with_execution: None,
    }
}

fn invoke(matches: clap::ArgMatches) -> StaticCliFuture {
    Box::pin(async move {
        let cli = Cli::from_arg_matches(&matches).map_err(|error| error.to_string())?;
        execute(cli.command)?;
        Ok(StaticCliOutcome::default())
    })
}

fn execute(command: Operation) -> Result<(), String> {
    let root = std::env::current_dir().map_err(|error| error.to_string())?;
    match command {
        Operation::Init {
            repositories,
            jobs,
            name,
            sign_in,
            sign_out,
        } => init::init(
            &root,
            repositories,
            &jobs,
            &name,
            &Changes { sign_in, sign_out },
        ),
        Operation::Plan {
            job: name,
            parts,
            all,
            agent,
            runners,
            per_runner,
        } => plan_run(
            &root,
            &name,
            parts,
            all,
            agent.as_deref(),
            (runners, per_runner),
        ),
        Operation::Work {
            job,
            parts,
            reports,
            at_once,
            agent,
            model,
            guidance,
            readers,
            claude,
            bcode,
        } => {
            let job = Job::load(&root, &job)?;
            let parts: Vec<Part> =
                serde_json::from_str(&parts).map_err(|error| format!("--parts: {error}"))?;
            let choice = parse_agent(agent.as_deref(), job.agent.as_deref())?;
            let bcode = bcode.unwrap_or_else(default_bcode_program);
            let backend = Backend::resolve(choice, claude, bcode, |name| std::env::var(name).ok())?;
            let agents = Agents {
                backend,
                model: model
                    .filter(|model| !model.is_empty())
                    .or_else(|| job.model.clone()),
                time: Duration::from_secs(job.minutes * 60),
                writes: true,
            };
            Work {
                root: &root,
                job: &job,
                agents: &agents,
                guidance: &guidance,
                readers: readers.map(|keys| Readers {
                    program: "age".into(),
                    keys,
                }),
            }
            .run(parts, at_once, &reports)
        }
        Operation::Verify { job, reports } => verify_run(&root, &job, &reports),
        Operation::Reply { stage } => reply(&root, stage),
        Operation::Finish {
            job: name,
            reports,
            repository,
            run,
            branch,
            verified,
            planned,
            picked,
        } => finish_run(
            &root,
            &name,
            &repository,
            &branch,
            &Run {
                reports: &reports,
                verified: verified.as_deref(),
                planned: planned.as_deref(),
                picked,
                id: &run,
            },
        ),
    }
}

fn verify_run(root: &Path, name: &str, reports: &Path) -> Result<(), String> {
    let job = Job::load(root, name)?;
    let mut reports = finish::reports(reports)?;
    let before = git(root, &["rev-parse", "HEAD"])?.trim().to_owned();
    let (commits, _) = finish::commit(root, name, &job, &mut reports, false)?;
    let Some(command) = job.verify.as_ref().filter(|_| commits > 0) else {
        return Ok(());
    };
    let found = finish::verify(root, command, &before)?;
    tell(
        "verified",
        &serde_json::to_string(&found).map_err(|error| error.to_string())?,
    )?;
    match found {
        Verified::Failed(_) => Err(format!("`{command}` fails because of the changes")),
        Verified::FailedBefore(_) => {
            println!("::warning::The check fails without the changes too.");
            Ok(())
        }
        Verified::Passed => Ok(()),
    }
}

fn plan_run(
    root: &Path,
    name: &str,
    mut parts: Vec<String>,
    all: bool,
    agent: Option<&str>,
    (runners, per_runner): (usize, usize),
) -> Result<(), String> {
    let job = Job::load(root, name)?;
    let choice = parse_agent(agent, job.agent.as_deref())?;
    for part in &mut parts {
        *part = part.trim().to_owned();
    }
    parts.retain(|part| !part.is_empty());
    let selection = match (all, parts.is_empty()) {
        (true, _) => Selection::All,
        (false, false) => Selection::Named(parts),
        (false, true) => Selection::Changed,
    };
    let parts = plan::select(root, name, &job, &selection)?;
    let count = parts.len();
    let groups = plan::spread(root, parts, runners, per_runner);
    println!("{count} parts on {} runners", groups.len());
    for (index, group) in groups.iter().enumerate() {
        let names: Vec<_> = group.iter().map(|part| part.name.as_str()).collect();
        println!("{}: {}", index + 1, names.join(", "));
    }
    // A matrix may not be empty.
    tell("any", if count == 0 { "false" } else { "true" })?;
    tell(
        "groups",
        &serde_json::to_string(&groups).map_err(|error| error.to_string())?,
    )?;
    tell("verify", &job.verify.is_some().to_string())?;
    tell("check", &(!job.check.is_empty()).to_string())?;
    tell("confidential", &job.confidential.to_string())?;
    tell("claude", &AgentChoice::needs_claude(choice).to_string())
}

/// Parses an effective agent choice from a run override or job setting.
pub fn parse_agent(
    override_agent: Option<&str>,
    job_agent: Option<&str>,
) -> Result<Option<AgentChoice>, String> {
    override_agent
        .filter(|value| !value.trim().is_empty())
        .or_else(|| job_agent.filter(|value| !value.trim().is_empty()))
        .map(AgentChoice::parse)
        .transpose()
}

/// Defaults to the running `bcode` binary when `--bcode` is not passed.
pub fn default_bcode_program() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("bcode"))
}

fn finish_run(
    root: &Path,
    name: &str,
    repository: &str,
    branch: &str,
    run: &Run<'_>,
) -> Result<(), String> {
    let job = Job::load(root, name)?;
    let mut reports = finish::reports(run.reports)?;
    if let Some(planned) = run.planned {
        let planned: Vec<Vec<Part>> =
            serde_json::from_str(planned).map_err(|error| format!("--planned: {error}"))?;
        finish::add_missing(&mut reports, &planned);
    }
    let (commits, record) = finish::commit(root, name, &job, &mut reports, run.picked)?;
    let verified: Option<Verified> = run
        .verified
        .filter(|text| !text.is_empty())
        .map(serde_json::from_str)
        .transpose()
        .map_err(|error| format!("--verified: {error}"))?;
    let mut text = finish::describe(
        &reports,
        verified.as_ref(),
        &format!("gh run download {} --repo {repository}", run.id),
    );
    if commits > 0 {
        let base = finish::default_branch(root, repository)?;
        let address = finish::publish(
            root,
            repository,
            &base,
            branch,
            &job.title,
            &format!("{text}\n{record}"),
        )?;
        println!("{address}");
        text = format!("[{}]({address})\n\n{text}", job.title);
    }
    summarize(&text)?;
    println!("{text}");
    let worked = reports
        .iter()
        .any(|report| matches!(report.state, State::Changed | State::Unchanged));
    if worked {
        Ok(())
    } else {
        Err("no part got done".to_owned())
    }
}

/// Tells the workflow's later steps a value.
pub fn tell(name: &str, value: &str) -> Result<(), String> {
    append("GITHUB_OUTPUT", &format!("{name}={value}\n"))
}

/// Adds to the page of the run.
fn summarize(text: &str) -> Result<(), String> {
    append("GITHUB_STEP_SUMMARY", text)
}

fn append(variable: &str, text: &str) -> Result<(), String> {
    let Some(path) = std::env::var_os(variable) else {
        return Ok(());
    };
    std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .map_err(|error| format!("{variable}: {error}"))
}
