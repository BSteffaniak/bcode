//! `bcode github-agents`: getting a repository ready, and the stages of a run, as the workflow calls
//! them.
use crate::{
    agent::Agents,
    finish::{self, Verified},
    git::git,
    init::{self, Changes, SignIn},
    job::{Job, Part},
    plan::{self, PlanOutcome, PlanRequest, Selection},
    reply::{
        cli::{Stage, execute as reply},
        github::Gh,
    },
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

#[derive(Debug, clap::Args)]
struct InitArgs {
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
    /// Set, change or remove a job's UTC schedule, as `JOB=CRON` (`daily`, `weekly`, `monthly`,
    /// a 5-field cron, or `off` to remove). May be repeated.
    #[arg(long)]
    schedule: Vec<String>,
    /// GitHub logins who may read what a confidential job (such as `security`) finds and does
    /// not fix, separated by commas.
    #[arg(long, value_delimiter = ',')]
    readers: Vec<String>,
    /// Packages to work on at most in one run for workflows updated with `--schedule`.
    #[arg(long)]
    max_packages: Option<usize>,
}

#[derive(Debug, clap::Args)]
struct PlanArgs {
    /// The job: a file in `.github/agents`, or `readme`, `rustdoc`, `security` or `tests`.
    job: String,
    /// Only these packages, separated by commas.
    #[arg(long, value_delimiter = ',', conflicts_with = "all")]
    parts: Vec<String>,
    /// Every package, not only those that changed since the job's last run.
    #[arg(long)]
    all: bool,
    /// Runners to use at most.
    #[arg(long, default_value_t = 10)]
    runners: usize,
    /// Packages for one runner on average. One may get more, as they are spread by size, and
    /// all may when the runners do not suffice.
    #[arg(long, default_value_t = 8)]
    per_runner: usize,
    /// Packages to work on at most in one run. Without this (or 0), a scheduled run takes at
    /// most 8 and a manual run takes all.
    #[arg(long, default_value_t = 0)]
    max_parts: usize,
    /// Whether this run started on a schedule.
    #[arg(long)]
    scheduled: bool,
    /// The repository, as OWNER/REPOSITORY, used to check open pull requests on scheduled runs.
    #[arg(long, env = "GITHUB_REPOSITORY")]
    repository: Option<String>,
    /// Whether the repository is private.
    #[arg(long, action = clap::ArgAction::Set, default_value_t = false)]
    private: bool,
    /// GitHub logins who may read what a confidential job finds and does not fix, separated by
    /// commas. Required for a scheduled run on a public repository.
    #[arg(long, value_delimiter = ',')]
    readers: Vec<String>,
    /// GitHub login of who started the run, used for manual runs of a confidential job without
    /// named readers.
    #[arg(long, env = "GITHUB_TRIGGERING_ACTOR")]
    actor: Option<String>,
}

#[derive(Debug, clap::Args)]
struct WorkArgs {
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
}

#[derive(Debug, Subcommand)]
enum Operation {
    /// Get repositories ready: add the workflows they lack and choose what their agents sign in with.
    ///
    /// Run it again at any time to see the sign-ins and to change them.
    Init(InitArgs),
    /// Select the parts to work on and spread them over runners.
    Plan(PlanArgs),
    /// Run the agents of one runner. They change nothing outside of the reports.
    Work(WorkArgs),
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
        /// Parts deferred by `plan` because of the package limit, as a JSON array of names.
        #[arg(long)]
        deferred: Option<String>,
        /// GitHub logins who may read unfixed confidential findings, separated by spaces or commas.
        #[arg(long, default_value = "")]
        readers: String,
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
    deferred: Option<&'run str>,
    readers: &'run str,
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
        Operation::Init(args) => {
            let schedules = args
                .schedule
                .iter()
                .map(|spec| init::parse_schedule_arg(spec))
                .collect::<Result<Vec<_>, _>>()?;
            let readers = plan::parse_readers(&args.readers)?;
            init::init(
                &root,
                args.repositories,
                &args.jobs,
                &args.name,
                &Changes {
                    sign_in: args.sign_in,
                    sign_out: args.sign_out,
                    schedules,
                    readers,
                    max_packages: args.max_packages,
                },
            )
        }
        Operation::Plan(args) => plan_run(&root, &args),
        Operation::Work(args) => work_run(&root, &args),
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
            deferred,
            readers,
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
                deferred: deferred.as_deref(),
                readers: &readers,
                picked,
                id: &run,
            },
        ),
    }
}

fn work_run(root: &Path, args: &WorkArgs) -> Result<(), String> {
    let job = Job::load(root, &args.job)?;
    let parts: Vec<Part> =
        serde_json::from_str(&args.parts).map_err(|error| format!("--parts: {error}"))?;
    let agents = Agents {
        program: args.claude.clone(),
        model: args
            .model
            .clone()
            .filter(|model| !model.is_empty())
            .or_else(|| job.model.clone()),
        time: Duration::from_secs(job.minutes * 60),
        writes: true,
    };
    Work {
        root,
        job: &job,
        agents: &agents,
        guidance: &args.guidance,
        readers: args.readers.clone().map(|keys| Readers {
            program: "age".into(),
            keys,
        }),
    }
    .run(parts, args.at_once, &args.reports)
}

fn verify_run(root: &Path, name: &str, reports: &Path) -> Result<(), String> {
    let job = Job::load(root, name)?;
    let mut reports = finish::reports(reports)?;
    let before = git(root, &["rev-parse", "HEAD"])?.trim().to_owned();
    let (commits, _) = finish::commit(root, name, &job, &mut reports, false, &[])?;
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

fn plan_run(root: &Path, args: &PlanArgs) -> Result<(), String> {
    let job = Job::load(root, &args.job)?;
    let parts: Vec<String> = args
        .parts
        .iter()
        .map(|part| part.trim().to_owned())
        .filter(|part| !part.is_empty())
        .collect();
    let selection = match (args.all, parts.is_empty()) {
        (true, _) => Selection::All,
        (false, false) => Selection::Named(parts),
        (false, true) => Selection::Changed,
    };
    let gh = std::env::var("GH_TOKEN")
        .ok()
        .filter(|token| !token.is_empty())
        .map(|token| Gh { token });
    let outcome = plan::plan(
        &PlanRequest {
            root,
            name: &args.job,
            job: &job,
            selection,
            runners: args.runners,
            per_runner: args.per_runner,
            max_parts: args.max_parts,
            scheduled: args.scheduled,
            private: args.private,
            readers: &args.readers,
            actor: args.actor.as_deref(),
            repository: args.repository.as_deref(),
        },
        gh.as_ref()
            .map(|gh| gh as &dyn crate::reply::github::GitHub),
    )?;
    match outcome {
        PlanOutcome::Skip { reason } => {
            println!("{reason}");
            summarize(&format!("{reason}\n"))?;
            tell("any", "false")?;
            tell("groups", "[]")?;
            tell("deferred", "[]")?;
            tell("verify", &job.verify.is_some().to_string())?;
            tell("check", &(!job.check.is_empty()).to_string())?;
            tell("confidential", &job.confidential.to_string())?;
            tell("readers", "")
        }
        PlanOutcome::Run {
            groups,
            deferred,
            readers,
        } => {
            let count: usize = groups.iter().map(Vec::len).sum();
            println!("{count} parts on {} runners", groups.len());
            for (index, group) in groups.iter().enumerate() {
                let names: Vec<_> = group.iter().map(|part| part.name.as_str()).collect();
                println!("{}: {}", index + 1, names.join(", "));
            }
            if !deferred.is_empty() {
                println!(
                    "{} more left for the next run because of the package limit",
                    deferred.len()
                );
            }
            // A matrix may not be empty.
            tell("any", if count == 0 { "false" } else { "true" })?;
            tell(
                "groups",
                &serde_json::to_string(&groups).map_err(|error| error.to_string())?,
            )?;
            tell(
                "deferred",
                &serde_json::to_string(&deferred).map_err(|error| error.to_string())?,
            )?;
            tell("verify", &job.verify.is_some().to_string())?;
            tell("check", &(!job.check.is_empty()).to_string())?;
            tell("confidential", &job.confidential.to_string())?;
            tell("readers", &readers.join(" "))
        }
    }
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
    let deferred: Vec<String> = run
        .deferred
        .filter(|text| !text.is_empty())
        .map(serde_json::from_str)
        .transpose()
        .map_err(|error| format!("--deferred: {error}"))?
        .unwrap_or_default();
    let readers = plan::parse_readers(&[run.readers.to_owned()])?;
    let (commits, record) = finish::commit(root, name, &job, &mut reports, run.picked, &deferred)?;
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
        &deferred,
        &readers,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_scheduled_workflow_flags() {
        let parsed = Cli::try_parse_from([
            "github-agents",
            "plan",
            "security",
            "--runners",
            "10",
            "--per-runner",
            "8",
            "--max-parts",
            "0",
            "--private",
            "false",
            "--readers=alice,bob",
            "--actor=",
            "--scheduled",
            "--parts=",
        ])
        .expect("plan cli");
        let Operation::Plan(args) = parsed.command else {
            panic!("expected plan");
        };
        assert_eq!(args.job, "security");
        assert!(args.scheduled);
        assert!(!args.private);
        assert_eq!(args.readers, ["alice", "bob"]);

        let parsed = Cli::try_parse_from([
            "github-agents",
            "init",
            "--schedule",
            "readme=weekly",
            "--schedule",
            "security=0 6 * * 1",
            "--readers",
            "alice,bob",
            "--max-packages",
            "4",
        ])
        .expect("init cli");
        let Operation::Init(args) = parsed.command else {
            panic!("expected init");
        };
        assert_eq!(args.schedule, ["readme=weekly", "security=0 6 * * 1"]);
        assert_eq!(args.readers, ["alice", "bob"]);
        assert_eq!(args.max_packages, Some(4));

        let parsed = Cli::try_parse_from([
            "github-agents",
            "finish",
            "security",
            "--reports",
            "/tmp/reports",
            "--repository",
            "o/r",
            "--branch",
            "agents/security-1-1",
            "--deferred",
            "[\"a\",\"b\"]",
            "--readers=alice bob",
            "--picked",
            "false",
        ])
        .expect("finish cli");
        assert!(matches!(parsed.command, Operation::Finish { .. }));
    }
}
