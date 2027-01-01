//! `bcode github-agents`: getting a repository ready, and the stages of a run, as the workflow calls
//! them.
use crate::{
    agent::Agents,
    finish::{self, ProgressLease, ProgressPublish, Verified},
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
    /// not fix, separated by commas. Applied to enabled confidential schedules.
    #[arg(long, value_delimiter = ',')]
    readers: Vec<String>,
    /// Packages to work on at most in one run for schedules enabled with `--schedule`.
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
    /// commas. Required for every scheduled run of a confidential job.
    #[arg(long, value_delimiter = ',')]
    readers: Vec<String>,
    /// GitHub login of who started the run, used for manual runs of a confidential job on a
    /// public repository without named readers.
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
        /// Git ref that triggered the run (e.g. `refs/heads/main`). Shared progress checkpoints
        /// are only updated for runs on the repository's default branch.
        #[arg(long, env = "GITHUB_REF")]
        git_ref: Option<String>,
        /// The repository's default branch name, used when updating shared progress checkpoints.
        /// Queried from GitHub when omitted.
        #[arg(long)]
        default_branch: Option<String>,
        /// Plan-time lease for the shared progress ref (`absent`, `stale`, or a commit OID) so
        /// stale reruns and concurrent runs cannot overwrite a newer checkpoint.
        #[arg(long)]
        progress_lease: Option<String>,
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
    git_ref: Option<&'run str>,
    default_branch: Option<&'run str>,
    progress_lease: Option<&'run str>,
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
            git_ref,
            default_branch,
            progress_lease,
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
                git_ref: git_ref.as_deref(),
                default_branch: default_branch.as_deref(),
                progress_lease: progress_lease.as_deref(),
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
    let token = std::env::var("GH_TOKEN")
        .ok()
        .filter(|token| !token.is_empty());
    let fetch_failed = token
        .as_deref()
        .is_some_and(|token| !fetch_progress(root, token, &args.job));
    let gh = token.map(|token| Gh { token });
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
            tell("progress-lease", "")?;
            tell("verify", &job.verify.is_some().to_string())?;
            tell("check", &(!job.check.is_empty()).to_string())?;
            tell("confidential", &job.confidential.to_string())?;
            tell("readers", "")
        }
        PlanOutcome::Run {
            groups,
            deferred,
            readers,
            progress_lease,
        } => {
            let progress_lease = if fetch_failed {
                ProgressLease::Stale
            } else {
                progress_lease
            };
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
            tell("progress-lease", progress_lease.as_output())?;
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
    let worked = reports
        .iter()
        .any(|report| matches!(report.state, State::Changed | State::Unchanged));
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
    } else if !run.picked && !reports.is_empty() {
        let lease = run
            .progress_lease
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ProgressLease::parse)
            .transpose()?;
        let save = || -> Result<ProgressPublish, String> {
            let base = match run.default_branch.filter(|branch| !branch.is_empty()) {
                Some(branch) => branch.to_owned(),
                None => finish::default_branch(root, repository)?,
            };
            finish::publish_progress_for_branch(
                root,
                name,
                &record,
                run.git_ref,
                &base,
                lease.as_ref(),
            )
        };
        match save() {
            Ok(ProgressPublish::Published) => {}
            Ok(ProgressPublish::SkippedBranch) => {
                println!(
                    "Skipping shared progress checkpoint for `{name}` because this run is not on \
                     the default branch."
                );
            }
            Ok(ProgressPublish::SkippedStale) => {
                let reference = finish::progress_ref(name);
                println!(
                    "::warning::Skipping shared progress checkpoint for `{name}` because a newer \
                     or unrelated checkpoint already exists. If `{reference}` is stuck after \
                     manual ref changes, clear it with `git push origin :{reference}`."
                );
            }
            Ok(ProgressPublish::SkippedConflict) => {
                println!(
                    "::warning::Skipping shared progress checkpoint for `{name}` because another \
                     run updated it concurrently."
                );
            }
            Err(error) if worked => return Err(error),
            Err(error) => {
                println!("::warning::Could not save failed-batch progress for `{name}`: {error}");
            }
        }
    }
    summarize(&text)?;
    println!("{text}");
    if worked {
        Ok(())
    } else {
        Err("no part got done".to_owned())
    }
}

/// Fetches a job's no-edit progress ref from `origin` if it exists. Returns `false` when fetching
/// failed for a reason other than the ref being absent.
fn fetch_progress(root: &Path, token: &str, job: &str) -> bool {
    let reference = finish::progress_ref(job);
    if let Err(error) = crate::reply::remote(
        root,
        token,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "origin",
            &format!("+{reference}:{reference}"),
        ],
    ) && !error.contains("couldn't find remote ref")
    {
        println!("::warning::Could not fetch progress ref `{reference}`: {error}");
        return false;
    }
    true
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

    fn make_bcode_stub(dir: &Path, name: &str, supports_new: bool) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;

        let path = dir.join(name);
        let script = if supports_new {
            "#!/bin/bash\n\
             if [[ \"$*\" == *\"--help\"* ]]; then\n\
               echo '--scheduled --max-parts --deferred --readers'\n\
               exit 0\n\
             fi\n\
             echo \"$*\" >>\"$CALL_LOG\"\n"
        } else {
            "#!/bin/bash\n\
             if [[ \"$*\" == *\"--help\"* ]]; then\n\
               echo '--runners --per-runner --all --parts --picked'\n\
               exit 0\n\
             fi\n\
             for arg in \"$@\"; do\n\
               case \"$arg\" in\n\
                 --max-parts*|--scheduled|--private*|--readers*|--actor*|--deferred*)\n\
                   echo \"unexpected argument '$arg'\" >&2; exit 2 ;;\n\
               esac\n\
             done\n\
             echo \"$*\" >>\"$CALL_LOG\"\n"
        };
        std::fs::write(&path, script).expect("write stub");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        path
    }

    #[test]
    fn workflow_feature_probes_match_cli_help_and_preserve_legacy_manual_runs() {
        let mut command = Cli::command();
        let plan_help = command
            .find_subcommand_mut("plan")
            .expect("plan subcommand")
            .render_help()
            .to_string();
        assert!(plan_help.contains("--scheduled"), "{plan_help}");
        let finish_help = command
            .find_subcommand_mut("finish")
            .expect("finish subcommand")
            .render_help()
            .to_string();
        assert!(finish_help.contains("--deferred"), "{finish_help}");
        assert!(finish_help.contains("--progress-lease"), "{finish_help}");

        let dir = tempfile::tempdir().expect("tempdir");
        let log_file = dir.path().join("calls.log");
        let legacy_bin = make_bcode_stub(dir.path(), "legacy-bcode", false);
        let new_bin = make_bcode_stub(dir.path(), "new-bcode", true);

        let plan_script = r#"
if "$BCODE" github-agents plan --help 2>&1 | grep -q -- '--scheduled'; then
  set -- --runners "$RUNNERS" --per-runner "$PER_RUNNER" --max-parts "$MAX_PACKAGES" \
    --private "$PRIVATE" --readers="$READERS" --actor="$ACTOR"
  if [ "$SCHEDULED" = true ]; then set -- "$@" --scheduled; fi
  if [ "$ALL" = true ]; then set -- "$@" --all; else set -- "$@" --parts="$PACKAGES"; fi
  "$BCODE" github-agents plan "$JOB" "$@"
else
  if [ "$SCHEDULED" = true ] || [ "$MAX_PACKAGES" != "0" ] || [ -n "$READERS" ]; then
    echo 'needs newer bcode' >&2; exit 1
  fi
  if [ "$ALL" = true ]; then set -- --all; else set -- --parts "$PACKAGES"; fi
  "$BCODE" github-agents plan "$JOB" --runners "$RUNNERS" --per-runner "$PER_RUNNER" "$@"
fi
"#;
        let finish_script = r#"
set -- --reports "$REPORTS" --branch "$BRANCH" --verified "" --planned "[]" --picked "false"
if "$BCODE" github-agents finish --help 2>&1 | grep -q -- '--deferred'; then
  set -- "$@" --deferred "$DEFERRED" --readers="$READERS"
elif [ -n "$DEFERRED" ] && [ "$DEFERRED" != "[]" ]; then
  echo 'needs newer bcode' >&2; exit 1
fi
"$BCODE" github-agents finish "$JOB" "$@"
"#;
        let run_plan = |bin: &Path, scheduled: &str, max_packages: &str, readers: &str| {
            std::process::Command::new("bash")
                .args(["-euo", "pipefail", "-c", plan_script])
                .env("BCODE", bin)
                .env("CALL_LOG", &log_file)
                .env("JOB", "security")
                .env("PACKAGES", "")
                .env("ALL", "false")
                .env("RUNNERS", "10")
                .env("PER_RUNNER", "8")
                .env("MAX_PACKAGES", max_packages)
                .env("SCHEDULED", scheduled)
                .env("PRIVATE", "false")
                .env("READERS", readers)
                .env("ACTOR", "starter")
                .output()
                .expect("run plan")
        };
        let run_finish = |bin: &Path, deferred: &str, readers: &str| {
            std::process::Command::new("bash")
                .args(["-euo", "pipefail", "-c", finish_script])
                .env("BCODE", bin)
                .env("CALL_LOG", &log_file)
                .env("JOB", "security")
                .env("REPORTS", "/tmp/reports")
                .env("BRANCH", "agents/security-1-1")
                .env("DEFERRED", deferred)
                .env("READERS", readers)
                .output()
                .expect("run finish")
        };

        assert!(run_plan(&legacy_bin, "false", "0", "").status.success());
        assert!(run_finish(&legacy_bin, "", "").status.success());
        assert!(!run_plan(&legacy_bin, "true", "0", "").status.success());
        assert!(!run_plan(&legacy_bin, "false", "4", "").status.success());
        assert!(
            !run_plan(&legacy_bin, "false", "0", "alice")
                .status
                .success()
        );
        assert!(!run_finish(&legacy_bin, "[\"pkg9\"]", "").status.success());
        assert!(run_plan(&new_bin, "true", "8", "alice").status.success());
        assert!(run_finish(&new_bin, "[\"pkg9\"]", "alice").status.success());

        let logged = std::fs::read_to_string(&log_file).expect("log");
        let lines: Vec<_> = logged.lines().collect();
        assert_eq!(lines.len(), 4, "{logged}");
        assert!(!lines[0].contains("--max-parts"), "{}", lines[0]);
        assert!(!lines[1].contains("--deferred"), "{}", lines[1]);
        assert!(lines[2].contains("--scheduled"), "{}", lines[2]);
        assert!(lines[2].contains("--max-parts 8"), "{}", lines[2]);
        assert!(lines[2].contains("--readers=alice"), "{}", lines[2]);
        assert!(lines[3].contains("--deferred [\"pkg9\"]"), "{}", lines[3]);
        assert!(lines[3].contains("--readers=alice"), "{}", lines[3]);
    }

    #[test]
    fn workflow_reader_key_fallback_applies_only_to_manual_runs() {
        let script = r#"
if [ -z "$READERS" ] && [ "$SCHEDULED" != true ]; then
  READERS="$ACTOR"
fi
read -ra logins <<<"$READERS" || true
if [ "${#logins[@]}" -eq 0 ]; then
  exit 1
fi
printf '%s\n' "${logins[@]}"
"#;
        let run = |scheduled: &str, readers: &str| {
            std::process::Command::new("bash")
                .args(["-euo", "pipefail", "-c", script])
                .env("SCHEDULED", scheduled)
                .env("READERS", readers)
                .env("ACTOR", "starter")
                .output()
                .expect("run reader fallback")
        };

        let manual = run("false", "");
        assert!(manual.status.success());
        assert_eq!(String::from_utf8_lossy(&manual.stdout).trim(), "starter");

        assert!(!run("true", "").status.success());

        let scheduled = run("true", "alice bob");
        assert!(scheduled.status.success());
        assert_eq!(
            String::from_utf8_lossy(&scheduled.stdout).trim(),
            "alice\nbob"
        );
    }

    fn seed_finish_repo_and_reports(place: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let origin = place.join("origin.git");
        let origin_url = origin.display().to_string();
        git(place, &["init", "--bare", "-q", &origin_url]).expect("bare");
        let seed = place.join("seed");
        std::fs::create_dir_all(seed.join("one/src")).expect("dir");
        std::fs::write(
            seed.join("Cargo.toml"),
            "[workspace]\nmembers = [\"one\"]\nresolver = \"2\"\n",
        )
        .expect("workspace");
        std::fs::write(
            seed.join("one/Cargo.toml"),
            "[package]\nname = \"one\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("pkg");
        std::fs::write(seed.join("one/src/lib.rs"), "pub fn one() {}\n").expect("lib");
        git(&seed, &["init", "-q", "-b", "main"]).expect("init");
        git(&seed, &["config", "user.name", "Test"]).expect("name");
        git(&seed, &["config", "user.email", "test@example.com"]).expect("email");
        git(&seed, &["add", "."]).expect("add");
        git(&seed, &["commit", "-q", "-m", "initial"]).expect("commit");
        git(&seed, &["remote", "add", "origin", &origin_url]).expect("remote");
        git(&seed, &["push", "-q", "origin", "main"]).expect("push main");

        let reports_dir = place.join("reports");
        std::fs::create_dir_all(&reports_dir).expect("reports dir");
        let report = crate::work::Report {
            part: Part {
                name: "one".to_owned(),
                path: "one".to_owned(),
            },
            state: State::Unchanged,
            note: "Unchanged.".to_owned(),
            elsewhere: Vec::new(),
            unchecked: Vec::new(),
            withheld: false,
            cost: 0.0,
            patch: String::new(),
            unfinished: false,
        };
        std::fs::write(
            reports_dir.join("one.json"),
            serde_json::to_string(&report).expect("json"),
        )
        .expect("write report");
        (origin, seed, reports_dir)
    }

    #[test]
    fn finish_run_skips_shared_checkpoint_on_divergent_branch_and_updates_on_default() {
        let place = tempfile::tempdir().expect("place");
        let (origin, seed, reports_dir) = seed_finish_repo_and_reports(place.path());
        let run_finish = |id: &str, deferred: &str, git_ref: &str, lease: &str| {
            finish_run(
                &seed,
                "rustdoc",
                "owner/repo",
                &format!("agents/rustdoc-{id}-1"),
                &Run {
                    reports: &reports_dir,
                    verified: None,
                    planned: None,
                    deferred: Some(deferred),
                    readers: "",
                    picked: false,
                    git_ref: Some(git_ref),
                    default_branch: Some("main"),
                    progress_lease: Some(lease),
                    id,
                },
            )
            .expect("finish_run");
        };

        // 1. Default-branch `finish_run` publishes the shared progress ref.
        run_finish("1", "[\"two\"]", "refs/heads/main", "absent");
        let reference = finish::progress_ref("rustdoc");
        let main_checkpoint = git(&origin, &["rev-parse", &reference])
            .expect("checkpoint exists on origin")
            .trim()
            .to_owned();

        // 2. Divergent feature-branch `finish_run` does NOT overwrite the shared checkpoint.
        git(&seed, &["checkout", "-q", "-b", "feature/other"]).expect("feature branch");
        std::fs::write(seed.join("one/src/lib.rs"), "pub fn feature() {}\n").expect("edit");
        git(&seed, &["commit", "-q", "-am", "feature change"]).expect("feature commit");
        run_finish("2", "[]", "refs/heads/feature/other", &main_checkpoint);
        assert_eq!(
            git(&origin, &["rev-parse", &reference])
                .expect("after feature")
                .trim(),
            main_checkpoint
        );

        // 3. Stale lease on default branch does NOT overwrite the checkpoint.
        run_finish("3", "[]", "refs/heads/main", "absent");
        assert_eq!(
            git(&origin, &["rev-parse", &reference])
                .expect("after conflict")
                .trim(),
            main_checkpoint
        );
    }
}
