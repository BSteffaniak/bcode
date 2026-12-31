//! Getting a repository ready: its workflows, and what their agents sign in with.
use crate::{
    git::{output, run},
    job::{self, Job},
    plan::parse_readers,
    reply::{github::Gh, mention::is_taken},
};
use clap::ValueEnum;
use serde::Deserialize;
use std::{io::Write as _, path::Path};

const WORKFLOW: &str = include_str!("workflow.yml");

/// The workflows of the jobs that start by themselves, and what they do.
const REPLIES: [(&str, &str, &str); 2] = [
    (
        "review",
        include_str!("reply/review.yml"),
        "review each pull request of people with write access, and others when asked",
    ),
    (
        "mention",
        include_str!("reply/mention.yml"),
        "answer people with write access, and open or update a pull request for them",
    ),
];

/// What agents in workflows can sign in with. The first one that a repository has is used.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum SignIn {
    /// An Anthropic API key.
    AnthropicKey,
    /// A Claude subscription.
    ClaudeSubscription,
}

impl SignIn {
    const fn title(self) -> &'static str {
        match self {
            Self::AnthropicKey => "Anthropic API key, billed by use",
            Self::ClaudeSubscription => "Claude subscription",
        }
    }

    /// The repository's secret that holds it.
    const fn secret(self) -> &'static str {
        match self {
            Self::AnthropicKey => "ANTHROPIC_API_KEY",
            Self::ClaudeSubscription => "CLAUDE_CODE_OAUTH_TOKEN",
        }
    }

    /// Gets it from the user.
    fn obtain(self) -> Result<String, String> {
        match self {
            Self::AnthropicKey => hidden("Paste the API key (input hidden): "),
            Self::ClaudeSubscription => {
                println!(
                    "Your browser opens. Check there which Claude account it is signed in with."
                );
                let status = std::process::Command::new("claude")
                    .arg("setup-token")
                    .status()
                    .map_err(|error| format!("could not run claude: {error}"))?;
                if !status.success() {
                    return Err("claude setup-token did not finish".to_owned());
                }
                let token = hidden("Paste the token (input hidden): ")?;
                bcode_claude_code::parse_setup_token(&token)
            }
        }
    }
}

/// A secret of the repository. Nobody can read its value.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Secret {
    name: String,
    updated_at: String,
}

/// What to change without asking.
#[derive(Debug, Default)]
pub struct Changes {
    /// Sign in with these, each replacing only its own secret.
    pub sign_in: Vec<SignIn>,
    /// Sign out of these.
    pub sign_out: Vec<SignIn>,
    /// Schedule updates, as `(job, cron)` where `None` removes the schedule.
    pub schedules: Vec<(String, Option<String>)>,
    /// GitHub logins who may read what a confidential job finds and does not fix.
    pub readers: Vec<String>,
    /// Package limit per run to write when updating schedules, if set.
    pub max_packages: Option<usize>,
}

/// Adds the workflows that the repository lacks, updates schedules, changes its sign-ins and, if
/// the user agrees, lets workflows open pull requests. What is right already stays as it is, so
/// this can run again at any time.
pub fn init(
    root: &Path,
    mut repositories: Vec<String>,
    jobs: &[String],
    name: &str,
    changes: &Changes,
) -> Result<(), String> {
    if repositories.is_empty() {
        let own = output(
            root,
            "gh",
            &[
                "repo",
                "view",
                "--json",
                "nameWithOwner",
                "--jq",
                ".nameWithOwner",
            ],
        )?;
        repositories.push(own.trim().to_owned());
    }
    check_name(root, name)?;
    let interactive =
        changes.sign_in.is_empty() && changes.sign_out.is_empty() && changes.schedules.is_empty();
    for repository in &repositories {
        if jobs.is_empty() && changes.schedules.is_empty() {
            for job in job::bundled_names() {
                add_workflow(root, repository, job, name)?;
            }
            for (job, _, does) in REPLIES {
                offer(root, repository, job, name, does)?;
            }
        }
        for job in jobs {
            add_workflow(root, repository, job, name)?;
        }
    }
    if !changes.schedules.is_empty() {
        for (job, cron) in &changes.schedules {
            apply_schedule(
                root,
                &repositories,
                job,
                cron.as_deref(),
                &changes.readers,
                changes.max_packages,
                name,
            )?;
        }
    } else if interactive {
        let schedule_jobs: Vec<String> = if jobs.is_empty() {
            job::bundled_names().map(str::to_owned).collect()
        } else {
            jobs.iter()
                .filter(|job| !is_reply_job(job))
                .cloned()
                .collect()
        };
        if !schedule_jobs.is_empty() {
            choose_schedules(root, &repositories, &schedule_jobs, name)?;
        }
    }
    if interactive {
        choose(root, &repositories)?;
    } else {
        for sign_in in &changes.sign_out {
            leave(root, &repositories, *sign_in)?;
        }
        for sign_in in &changes.sign_in {
            enter(root, &repositories, *sign_in)?;
        }
    }
    for repository in &repositories {
        allow_pull_requests(root, repository)?;
    }
    Ok(())
}

fn is_reply_job(job: &str) -> bool {
    REPLIES.iter().any(|(reply, _, _)| *reply == job)
}

/// Parses a `--schedule` argument of the form `JOB=SCHEDULE`.
pub fn parse_schedule_arg(spec: &str) -> Result<(String, Option<String>), String> {
    let Some((job, schedule)) = spec.split_once('=') else {
        return Err(format!(
            "`{spec}` must be `JOB=SCHEDULE`, such as `readme=weekly` or `readme=off`"
        ));
    };
    let job = job.trim();
    if job.is_empty() || !job::is_name(job) {
        return Err(format!("`{job}` cannot be the name of a job"));
    }
    if is_reply_job(job) {
        return Err(format!("`{job}` runs on GitHub events, not on a schedule"));
    }
    let cron = parse_schedule(schedule)?;
    Ok((job.to_owned(), cron))
}

/// Parses a schedule choice: `daily`, `weekly`, `monthly`, a 5-field UTC cron expression, or
/// `off`/`none`/`remove` to remove a schedule.
pub fn parse_schedule(input: &str) -> Result<Option<String>, String> {
    let trimmed = input.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "off" | "none" | "remove" => Ok(None),
        "daily" => Ok(Some("0 6 * * *".to_owned())),
        "weekly" => Ok(Some("0 6 * * 1".to_owned())),
        "monthly" => Ok(Some("0 6 1 * *".to_owned())),
        _ => validate_cron(trimmed).map(Some),
    }
}

/// Validates a five-field GitHub Actions UTC cron expression and returns its normalized form.
pub fn validate_cron(expr: &str) -> Result<String, String> {
    const MONTHS: [&str; 12] = [
        "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
    ];
    const DAYS: [&str; 7] = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];
    const SPECS: [(&str, u8, u8, &[&str]); 5] = [
        ("minute", 0, 59, &[]),
        ("hour", 0, 23, &[]),
        ("day of month", 1, 31, &[]),
        ("month", 1, 12, &MONTHS),
        ("day of week", 0, 7, &DAYS),
    ];
    let fields: Vec<&str> = expr.split_ascii_whitespace().collect();
    if fields.len() != 5 {
        return Err(format!(
            "`{expr}` is not a 5-field UTC cron expression (e.g. `0 6 * * 1`, `daily`, `weekly`, \
             or `off`)"
        ));
    }
    for (field, (label, min, max, names)) in fields.iter().zip(SPECS) {
        for item in field.split(',') {
            if item.is_empty() {
                return Err(format!("empty entry in cron {label} field `{field}`"));
            }
            let (base, step) = match item.split_once('/') {
                Some((base, step)) => (base, Some(step)),
                None => (item, None),
            };
            if let Some(step) = step {
                let parsed: u8 = step.parse().map_err(|_| {
                    format!("invalid step `{step}` in cron {label} field `{field}`")
                })?;
                if parsed == 0 {
                    return Err(format!(
                        "step must be at least 1 in cron {label} field `{field}`"
                    ));
                }
            }
            if base == "*" {
                continue;
            }
            if let Some((start, end)) = base.split_once('-') {
                let start = parse_cron_value(start, min, max, names, label)?;
                let end = parse_cron_value(end, min, max, names, label)?;
                if start > end {
                    return Err(format!(
                        "range `{base}` is reversed in cron {label} field `{field}`"
                    ));
                }
            } else {
                parse_cron_value(base, min, max, names, label)?;
            }
        }
    }
    Ok(fields.join(" "))
}

fn parse_cron_value(
    token: &str,
    min: u8,
    max: u8,
    names: &[&str],
    label: &str,
) -> Result<u8, String> {
    if let Ok(value) = token.parse::<u8>() {
        if (min..=max).contains(&value) {
            return Ok(value);
        }
        return Err(format!(
            "`{token}` is out of range ({min}..={max}) for cron {label}"
        ));
    }
    let upper = token.to_ascii_uppercase();
    if let Some(index) = names.iter().position(|name| *name == upper) {
        let value = min + u8::try_from(index).unwrap_or(u8::MAX);
        if value <= max {
            return Ok(value);
        }
    }
    Err(format!("invalid value `{token}` in cron {label} field"))
}

/// Interactive schedule menu: shows each job's current schedule and lets the user add, change or
/// remove one. Pressing Enter keeps everything as it is.
fn choose_schedules(
    root: &Path,
    repositories: &[String],
    jobs: &[String],
    name: &str,
) -> Result<(), String> {
    let question = if repositories.len() > 1 {
        "Number to change schedule in all of them, or Enter to keep: "
    } else {
        "Number to change schedule, or Enter to keep: "
    };
    loop {
        for repository in repositories {
            let mut rows = Vec::new();
            for job in jobs {
                let state = match read_workflow(root, repository, job)? {
                    Some((yaml, _)) => (read_schedule(&yaml), read_readers(&yaml)),
                    None => (None, Vec::new()),
                };
                rows.push((job.as_str(), state.0, state.1));
            }
            println!(
                "\n{repository}: schedules (UTC; none runs by itself unless set)\n{}",
                schedule_table(&rows)
            );
        }
        let answer = ask(question)?;
        if answer.is_empty() {
            return Ok(());
        }
        let chosen = answer
            .parse::<usize>()
            .ok()
            .and_then(|number| jobs.get(number.checked_sub(1)?));
        let Some(job) = chosen else {
            println!("There is no {answer}.");
            continue;
        };
        let prompt = format!(
            "Schedule for `{job}` in UTC (`daily`, `weekly`, `monthly`, 5-field cron, `off` to \
             remove, or Enter to keep): "
        );
        let choice = ask(&prompt)?;
        if choice.is_empty() {
            continue;
        }
        let cron = match parse_schedule(&choice) {
            Ok(cron) => cron,
            Err(error) => {
                println!("{error}");
                continue;
            }
        };
        let loaded = match Job::load(root, job) {
            Ok(loaded) => loaded,
            Err(error) => {
                println!("{error}");
                continue;
            }
        };
        let readers = if cron.is_some() && loaded.confidential {
            let hint = if let [only] = repositories {
                let existing = read_workflow(root, only, job)
                    .ok()
                    .flatten()
                    .map_or_default(|(yaml, _)| read_readers(&yaml));
                if existing.is_empty() {
                    String::new()
                } else {
                    format!(" [current: {}]", existing.join(", "))
                }
            } else {
                " (leave blank to keep each repository's existing readers)".to_owned()
            };
            let input = ask(&format!(
                "GitHub logins who may read unfixed `{job}` findings (comma-separated, required \
                 for every scheduled run){hint}: "
            ))?;
            if input.is_empty() {
                Vec::new()
            } else {
                match parse_readers(&[input]) {
                    Ok(parsed) => parsed,
                    Err(error) => {
                        println!("{error}");
                        continue;
                    }
                }
            }
        } else {
            Vec::new()
        };
        if let Err(error) = apply_schedule(
            root,
            repositories,
            job,
            cron.as_deref(),
            &readers,
            None,
            name,
        ) {
            println!("{error}");
        }
    }
}

fn schedule_table(rows: &[(&str, Option<String>, Vec<String>)]) -> String {
    let mut lines = Vec::new();
    for (index, (job, cron, readers)) in rows.iter().enumerate() {
        let state = match cron {
            Some(cron) if !readers.is_empty() => {
                format!("{cron} (readers: {})", readers.join(", "))
            }
            Some(cron) => cron.clone(),
            None => "manual only".to_owned(),
        };
        lines.push(format!("  {}. {:<14}{state}\n", index + 1, job));
    }
    lines.concat()
}

struct PlannedWorkflowUpdate {
    repository: String,
    original: String,
    updated: String,
    sha: Option<String>,
}

/// Computes and validates schedule updates across all target repositories before any write occurs,
/// keeping each repository's own existing readers when `readers_override` is empty.
fn plan_schedule_updates(
    entries: &[(String, String, Option<String>)],
    job: &str,
    confidential: bool,
    cron: Option<&str>,
    readers_override: &[String],
    max_packages: Option<usize>,
) -> Result<Vec<PlannedWorkflowUpdate>, String> {
    let mut planned = Vec::with_capacity(entries.len());
    for (repository, yaml, sha) in entries {
        let existing_readers = read_readers(yaml);
        let effective_readers = if readers_override.is_empty() {
            existing_readers.as_slice()
        } else {
            readers_override
        };
        if cron.is_some() && confidential && effective_readers.is_empty() {
            return Err(format!(
                "`{job}` is confidential and {repository} has no readers configured; pass \
                 `--readers` (or name who may read unfixed findings) before adding a schedule"
            ));
        }
        let mut updated = set_schedule(yaml, cron)?;
        if !readers_override.is_empty() {
            let quoted = serde_json::to_string(&readers_override.join(","))
                .map_err(|error| error.to_string())?;
            updated = set_with_input(&updated, "readers", Some(&quoted))?;
        }
        if let Some(limit) = max_packages {
            let value = limit.to_string();
            updated = set_with_input(&updated, "max-packages", Some(&value))?;
        }
        planned.push(PlannedWorkflowUpdate {
            repository: repository.clone(),
            original: yaml.clone(),
            updated,
            sha: sha.clone(),
        });
    }
    Ok(planned)
}

fn apply_schedule(
    root: &Path,
    repositories: &[String],
    job: &str,
    cron: Option<&str>,
    readers: &[String],
    max_packages: Option<usize>,
    name: &str,
) -> Result<(), String> {
    let loaded = Job::load(root, job)?;
    let mut entries = Vec::with_capacity(repositories.len());
    for repository in repositories {
        let existing = read_workflow(root, repository, job)?;
        let (yaml, sha) = match existing {
            Some((yaml, sha)) => (yaml, Some(sha)),
            None => (workflow(root, job, name)?, None),
        };
        entries.push((repository.clone(), yaml, sha));
    }
    let updates = plan_schedule_updates(
        &entries,
        job,
        loaded.confidential,
        cron,
        readers,
        max_packages,
    )?;
    for update in updates {
        let repository = &update.repository;
        if update.sha.is_some() && update.updated == update.original {
            println!("No schedule change for .github/workflows/agents-{job}.yml in {repository}.");
            continue;
        }
        let message = match (update.sha.is_some(), cron) {
            (false, Some(_)) => format!("Add scheduled workflow agents-{job} [skip ci]"),
            (false, None) => format!("Add the workflow agents-{job} [skip ci]"),
            (true, Some(_)) => format!("Update schedule for agents-{job} [skip ci]"),
            (true, None) => format!("Remove schedule for agents-{job} [skip ci]"),
        };
        write_workflow(
            root,
            repository,
            job,
            &update.updated,
            update.sha.as_deref(),
            &message,
        )?;
        match cron {
            Some(expr) => println!(
                "Scheduled .github/workflows/agents-{job}.yml in {repository} ({expr} UTC)."
            ),
            None => println!(
                "Removed schedule from .github/workflows/agents-{job}.yml in {repository}."
            ),
        }
    }
    Ok(())
}

/// Shows the sign-ins and changes them, in all of the repositories alike, until the user is done.
fn choose(root: &Path, repositories: &[String]) -> Result<(), String> {
    let question = if repositories.len() > 1 {
        "Number to change in all of them, or Enter when done: "
    } else {
        "Number to change, or Enter when done: "
    };
    loop {
        let mut there = Vec::new();
        for repository in repositories {
            let secrets = secrets(root, repository)?;
            println!(
                "\n{repository}: what its agents sign in with\n{}",
                table(&secrets)
            );
            there.extend(secrets);
        }
        let answer = ask(question)?;
        if answer.is_empty() {
            return Ok(());
        }
        let chosen = answer
            .parse::<usize>()
            .ok()
            .and_then(|number| SignIn::value_variants().get(number.checked_sub(1)?));
        let Some(chosen) = chosen.copied() else {
            println!("There is no {answer}.");
            continue;
        };
        let there = there.iter().any(|secret| secret.name == chosen.secret());
        let result = if there {
            match ask("r to replace it, d to sign out, or Enter to keep it: ")?.as_str() {
                "r" => enter(root, repositories, chosen),
                "d" => leave(root, repositories, chosen),
                _ => Ok(()),
            }
        } else {
            enter(root, repositories, chosen)
        };
        // One that did not work is no reason to end; the user sees what is there now.
        if let Err(error) = result {
            println!("{error}");
        }
    }
}

fn table(secrets: &[Secret]) -> String {
    let mut used = false;
    let mut lines = Vec::new();
    for (index, sign_in) in SignIn::value_variants().iter().enumerate() {
        let state = secrets
            .iter()
            .find(|secret| secret.name == sign_in.secret())
            .map_or_else(
                || "not signed in".to_owned(),
                |secret| {
                    let day = secret.updated_at.split('T').next().unwrap_or_default();
                    let note = if used {
                        ", not used while there is one above"
                    } else {
                        ""
                    };
                    used = true;
                    format!("signed in {day}{note}")
                },
            );
        lines.push(format!("  {}. {:<34}{state}\n", index + 1, sign_in.title()));
    }
    lines.concat()
}

fn secrets(root: &Path, repository: &str) -> Result<Vec<Secret>, String> {
    let text = output(
        root,
        "gh",
        &[
            "secret",
            "list",
            "--repo",
            repository,
            "--json",
            "name,updatedAt",
        ],
    )?;
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str(&text).map_err(|error| format!("gh: {error}"))
}

fn enter(root: &Path, repositories: &[String], sign_in: SignIn) -> Result<(), String> {
    let value = sign_in.obtain()?;
    if value.is_empty() {
        return Err("Nothing was given, so nothing changed.".to_owned());
    }
    for repository in repositories {
        run(
            root,
            "gh",
            &["secret", "set", sign_in.secret(), "--repo", repository],
            Some(&value),
        )?;
        println!("{repository} has the secret {}.", sign_in.secret());
    }
    Ok(())
}

fn leave(root: &Path, repositories: &[String], sign_in: SignIn) -> Result<(), String> {
    for repository in repositories {
        if secrets(root, repository)?
            .iter()
            .any(|secret| secret.name == sign_in.secret())
        {
            output(
                root,
                "gh",
                &["secret", "delete", sign_in.secret(), "--repo", repository],
            )?;
        }
        println!("{repository} has no secret {}.", sign_in.secret());
    }
    println!("What it held stays valid until you revoke it where you made it.");
    Ok(())
}

/// Refuses a name that would notify somebody each time, or that is none.
fn check_name(root: &Path, name: &str) -> Result<(), String> {
    let sign = name.chars().next().unwrap_or(' ');
    let is_word = name.len() > 1
        && "/@!".contains(sign)
        && name[1..]
            .chars()
            .all(|letter| letter.is_ascii_alphanumeric() || "-_".contains(letter));
    if !is_word {
        return Err(format!(
            "`{name}` cannot be the bot's name: it takes `/`, `@` or `!` and then letters, digits or \
             hyphens, such as `/bcode`"
        ));
    }
    if name.starts_with('@') {
        let token = output(root, "gh", &["auth", "token"])?.trim().to_owned();
        if is_taken(&Gh { token }, name, "")? {
            return Err(format!(
                "`{name}` is the login of somebody on GitHub, who would be notified each time. Take \
                 another name, such as `/bcode`."
            ));
        }
    }
    Ok(())
}

fn workflow_path(repository: &str, job: &str) -> String {
    format!("repos/{repository}/contents/.github/workflows/agents-{job}.yml")
}

fn has_workflow(root: &Path, repository: &str, job: &str) -> Result<bool, String> {
    match output(
        root,
        "gh",
        &["api", &workflow_path(repository, job), "--silent"],
    ) {
        Ok(_) => Ok(true),
        Err(error) if error.contains("404") => Ok(false),
        Err(error) => Err(error),
    }
}

/// Whether the workflow is there already. It stays as it is then, which the user is told.
fn is_kept(root: &Path, repository: &str, job: &str) -> Result<bool, String> {
    let is_there = has_workflow(root, repository, job)?;
    if is_there {
        println!("Kept .github/workflows/agents-{job}.yml in {repository} as it is.");
    }
    Ok(is_there)
}

/// Adds a job that starts by itself, if the user wants it.
fn offer(root: &Path, repository: &str, job: &str, name: &str, does: &str) -> Result<(), String> {
    if is_kept(root, repository, job)? {
        return Ok(());
    }
    let answer = ask(&format!(
        "Shall agents in {repository} {does}? They start by themselves and use its sign-in, up to 20 \
         times a day. [y/N] "
    ))?;
    if matches!(answer.to_lowercase().as_str(), "y" | "yes") {
        add_workflow(root, repository, job, name)?;
    }
    Ok(())
}

/// The workflow of a job, whose bot has this name.
fn workflow(root: &Path, job: &str, name: &str) -> Result<String, String> {
    if let Some((_, workflow, _)) = REPLIES.iter().find(|(reply, _, _)| *reply == job) {
        return Ok(workflow.replace("NAME", name));
    }
    let title = Job::load(root, job)?.title;
    let title = serde_json::to_string(&title).map_err(|error| error.to_string())?;
    Ok(WORKFLOW.replace("TITLE", &title).replace("JOB", job))
}

#[derive(Deserialize)]
struct ContentsFile {
    content: String,
    sha: String,
}

fn read_workflow(
    root: &Path,
    repository: &str,
    job: &str,
) -> Result<Option<(String, String)>, String> {
    let text = match output(root, "gh", &["api", &workflow_path(repository, job)]) {
        Ok(text) => text,
        Err(error) if error.contains("404") => return Ok(None),
        Err(error) => return Err(error),
    };
    let file: ContentsFile = serde_json::from_str(&text).map_err(|error| format!("gh: {error}"))?;
    let compact: String = file
        .content
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect();
    let decoded = run(root, "base64", &["--decode"], Some(&compact))?;
    Ok(Some((decoded, file.sha)))
}

fn write_workflow(
    root: &Path,
    repository: &str,
    job: &str,
    workflow: &str,
    sha: Option<&str>,
    message: &str,
) -> Result<(), String> {
    let path = workflow_path(repository, job);
    let encoded = run(root, "base64", &[], Some(workflow))?.replace('\n', "");
    let message_field = format!("message={message}");
    let content_field = format!("content={encoded}");
    let sha_field = sha.map(|sha| format!("sha={sha}"));
    let mut args = vec![
        "api",
        &path,
        "--silent",
        "--method",
        "PUT",
        "--field",
        &message_field,
        "--field",
        &content_field,
    ];
    if let Some(sha_field) = sha_field.as_deref() {
        args.extend(["--field", sha_field]);
    }
    output(root, "gh", &args)?;
    Ok(())
}

/// Extracts the first cron schedule from a workflow's `on.schedule` block, if present.
pub fn read_schedule(yaml: &str) -> Option<String> {
    let lines: Vec<&str> = yaml.lines().collect();
    let (on_start, on_end) = find_top_section(&lines, "on:")?;
    let child_indent = first_child_indent(&lines, on_start + 1, on_end)?;
    let (sched_start, sched_end) =
        find_block(&lines, on_start + 1, on_end, child_indent, "schedule:")?;
    for line in &lines[sched_start + 1..sched_end] {
        let trimmed = line.trim();
        let rest = trimmed
            .strip_prefix("- cron:")
            .or_else(|| trimmed.strip_prefix("cron:"));
        if let Some(value) = rest {
            let unquoted = unquote_yaml(value);
            if !unquoted.is_empty() {
                return Some(unquoted);
            }
        }
    }
    None
}

/// Extracts configured reader logins from the reusable agents job's `with.readers` input, if
/// present.
#[must_use]
pub fn read_readers(yaml: &str) -> Vec<String> {
    let lines: Vec<&str> = yaml.lines().collect();
    let Ok((with_start, with_end, item_indent)) = find_agents_with_block(&lines) else {
        return Vec::new();
    };
    let Some((key_idx, _)) = find_block(&lines, with_start + 1, with_end, item_indent, "readers:")
    else {
        return Vec::new();
    };
    let Some((_, raw)) = lines[key_idx].split_once("readers:") else {
        return Vec::new();
    };
    let value = unquote_yaml(raw);
    parse_readers(&[value]).unwrap_or_default()
}

/// Adds, replaces, or removes the `on.schedule` block in a workflow YAML without touching user
/// customizations. When adding or updating a schedule, also ensures dispatch inputs on the
/// reusable agents job fall back to schedule-safe defaults.
pub fn set_schedule(yaml: &str, cron: Option<&str>) -> Result<String, String> {
    let trailing_newline = yaml.ends_with('\n');
    let mut lines: Vec<String> = yaml.lines().map(str::to_owned).collect();
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    if cron.is_some() {
        // Reject missing or ambiguous agents workflow calls before editing.
        find_agents_with_block(&refs)?;
    }
    let Some((on_start, on_end)) = find_top_section(&refs, "on:") else {
        return Err("workflow has no `on:` section".to_owned());
    };
    let child_indent = first_child_indent(&refs, on_start + 1, on_end).unwrap_or(2);
    let existing = find_block(&refs, on_start + 1, on_end, child_indent, "schedule:");
    let indent = " ".repeat(child_indent);
    match (existing, cron) {
        (Some((start, end)), Some(expr)) => {
            let quoted = serde_json::to_string(expr).map_err(|error| error.to_string())?;
            let replacement = [
                format!("{indent}schedule:"),
                format!("{indent}  - cron: {quoted}"),
            ];
            lines.splice(start..end, replacement);
        }
        (Some((start, end)), None) => {
            lines.drain(start..end);
        }
        (None, Some(expr)) => {
            let quoted = serde_json::to_string(expr).map_err(|error| error.to_string())?;
            let inserted = [
                format!("{indent}schedule:"),
                format!("{indent}  - cron: {quoted}"),
            ];
            let at = on_start + 1;
            lines.splice(at..at, inserted);
        }
        (None, None) => {}
    }
    if cron.is_some() {
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let (with_start, with_end, _) = find_agents_with_block(&refs)?;
        for line in &mut lines[with_start + 1..with_end] {
            upgrade_dispatch_input(line);
        }
    }
    let mut out = lines.join("\n");
    if trailing_newline {
        out.push('\n');
    }
    Ok(out)
}

/// Sets or removes a single key under the reusable agents job's `with:` section.
pub fn set_with_input(yaml: &str, key: &str, value: Option<&str>) -> Result<String, String> {
    let trailing_newline = yaml.ends_with('\n');
    let mut lines: Vec<String> = yaml.lines().map(str::to_owned).collect();
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let (with_start, with_end, item_indent) = find_agents_with_block(&refs)?;
    let prefix = format!("{key}:");
    let spaces = " ".repeat(item_indent);
    let existing = find_block(&refs, with_start + 1, with_end, item_indent, &prefix);
    match (existing, value) {
        (Some((start, end)), Some(val)) => {
            lines.splice(start..end, [format!("{spaces}{key}: {val}")]);
        }
        (Some((start, end)), None) => {
            lines.drain(start..end);
        }
        (None, Some(val)) => {
            let insert_at = find_block(&refs, with_start + 1, with_end, item_indent, "packages:")
                .map_or(with_end, |(start, _)| start);
            lines.insert(insert_at, format!("{spaces}{key}: {val}"));
        }
        (None, None) => {}
    }
    let mut out = lines.join("\n");
    if trailing_newline {
        out.push('\n');
    }
    Ok(out)
}

fn upgrade_dispatch_input(line: &mut String) {
    const UPGRADES: [(&str, &str); 5] = [
        (
            "packages: ${{ inputs.packages }}",
            "packages: ${{ inputs.packages || '' }}",
        ),
        ("all: ${{ inputs.all }}", "all: ${{ inputs.all == true }}"),
        (
            "guidance: ${{ inputs.guidance }}",
            "guidance: ${{ inputs.guidance || '' }}",
        ),
        (
            "model: ${{ inputs.model }}",
            "model: ${{ inputs.model || '' }}",
        ),
        (
            "runners: ${{ fromJSON(inputs.runners) }}",
            "runners: ${{ fromJSON(inputs.runners || 10) }}",
        ),
    ];
    for (old, new) in UPGRADES {
        if line.trim() == old {
            let indent = leading_spaces(line);
            *line = format!("{}{new}", " ".repeat(indent));
            break;
        }
    }
}

fn leading_spaces(line: &str) -> usize {
    line.bytes().take_while(|byte| *byte == b' ').count()
}

fn find_top_section(lines: &[&str], header: &str) -> Option<(usize, usize)> {
    let start = lines.iter().position(|line| {
        leading_spaces(line) == 0 && (line.trim() == header || line.starts_with(header))
    })?;
    let mut end = lines.len();
    for (idx, line) in lines.iter().enumerate().skip(start + 1) {
        let trimmed = line.trim();
        if !trimmed.is_empty() && !trimmed.starts_with('#') && leading_spaces(line) == 0 {
            end = idx;
            break;
        }
    }
    while end > start + 1 && lines[end - 1].trim().is_empty() {
        end -= 1;
    }
    Some((start, end))
}

fn first_child_indent(lines: &[&str], start: usize, end: usize) -> Option<usize> {
    lines[start..end].iter().find_map(|line| {
        let trimmed = line.trim();
        (!trimmed.is_empty() && !trimmed.starts_with('#')).then(|| leading_spaces(line))
    })
}

fn find_block(
    lines: &[&str],
    start: usize,
    end: usize,
    indent: usize,
    prefix: &str,
) -> Option<(usize, usize)> {
    let block_start = (start..end).find(|&idx| {
        let line = lines[idx];
        leading_spaces(line) == indent && line.trim_start().starts_with(prefix)
    })?;
    let mut block_end = end;
    for (idx, line) in lines.iter().enumerate().take(end).skip(block_start + 1) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if leading_spaces(line) <= indent {
            block_end = idx;
            break;
        }
    }
    while block_end > block_start + 1 && lines[block_end - 1].trim().is_empty() {
        block_end -= 1;
    }
    Some((block_start, block_end))
}

fn is_agents_workflow_ref(uses: &str) -> bool {
    let value = unquote_yaml(uses);
    let path = value
        .split_once('@')
        .map_or(value.as_str(), |(path, _)| path);
    path == "./.github/workflows/agents.yml" || path.ends_with("/.github/workflows/agents.yml")
}

/// Finds the `with:` block of the single job under `jobs:` that calls `.github/workflows/agents.yml`.
/// Rejects workflows with zero or multiple matching jobs so edits never touch an unrelated job.
fn find_agents_with_block(lines: &[&str]) -> Result<(usize, usize, usize), String> {
    let Some((section_start, section_end)) = find_top_section(lines, "jobs:") else {
        return Err("workflow has no `jobs:` section".to_owned());
    };
    let Some(job_indent) = first_child_indent(lines, section_start + 1, section_end) else {
        return Err("workflow has no jobs under `jobs:`".to_owned());
    };
    let mut entry_starts = Vec::new();
    for (idx, line) in lines
        .iter()
        .enumerate()
        .take(section_end)
        .skip(section_start + 1)
    {
        let trimmed = line.trim();
        if !trimmed.is_empty() && !trimmed.starts_with('#') && leading_spaces(line) == job_indent {
            entry_starts.push(idx);
        }
    }
    let mut matches = Vec::new();
    for (pos, &entry_start) in entry_starts.iter().enumerate() {
        let mut entry_end = entry_starts.get(pos + 1).copied().unwrap_or(section_end);
        while entry_end > entry_start + 1 && lines[entry_end - 1].trim().is_empty() {
            entry_end -= 1;
        }
        let Some(prop_indent) = first_child_indent(lines, entry_start + 1, entry_end) else {
            continue;
        };
        let Some((uses_idx, _)) =
            find_block(lines, entry_start + 1, entry_end, prop_indent, "uses:")
        else {
            continue;
        };
        let Some((_, uses_value)) = lines[uses_idx].split_once("uses:") else {
            continue;
        };
        if is_agents_workflow_ref(uses_value) {
            matches.push((entry_start, entry_end, prop_indent));
        }
    }
    let [(entry_start, entry_end, prop_indent)] = matches.as_slice() else {
        return Err(if matches.is_empty() {
            "workflow has no job calling `.github/workflows/agents.yml`".to_owned()
        } else {
            "workflow has multiple jobs calling `.github/workflows/agents.yml`; edit it by hand"
                .to_owned()
        });
    };
    let Some((with_start, with_end)) =
        find_block(lines, entry_start + 1, *entry_end, *prop_indent, "with:")
    else {
        return Err("the agents job has no `with:` section".to_owned());
    };
    let item_indent =
        first_child_indent(lines, with_start + 1, with_end).unwrap_or(prop_indent + 2);
    Ok((with_start, with_end, item_indent))
}

fn unquote_yaml(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    {
        return serde_json::from_str::<String>(trimmed).unwrap_or_else(|_| inner.to_owned());
    }
    if let Some(inner) = trimmed
        .strip_prefix('\'')
        .and_then(|rest| rest.strip_suffix('\''))
    {
        return inner.replace("''", "'");
    }
    trimmed
        .split_once(" #")
        .map_or(trimmed, |(value, _)| value)
        .trim()
        .to_owned()
}

fn add_workflow(root: &Path, repository: &str, job: &str, name: &str) -> Result<(), String> {
    if is_kept(root, repository, job)? {
        return Ok(());
    }
    let workflow = workflow(root, job, name)?;
    write_workflow(
        root,
        repository,
        job,
        &workflow,
        None,
        // It changes nothing that is worth testing.
        &format!("Add the workflow agents-{job} [skip ci]"),
    )?;
    println!("Added .github/workflows/agents-{job}.yml to {repository}.");
    Ok(())
}

fn allow_pull_requests(root: &Path, repository: &str) -> Result<(), String> {
    let path = format!("repos/{repository}/actions/permissions/workflow");
    let allowed = output(
        root,
        "gh",
        &["api", &path, "--jq", ".can_approve_pull_request_reviews"],
    )?;
    if allowed.trim() == "true" {
        return Ok(());
    }
    let answer = ask(&format!(
        "GitHub does not let workflows open pull requests in {repository} yet. Allow it, so that \
         the agents can? The same setting lets workflows approve pull requests. [Y/n] "
    ))?;
    if !matches!(answer.to_lowercase().as_str(), "" | "y" | "yes") {
        println!("Runs push a branch then, and link to it.");
        return Ok(());
    }
    output(
        root,
        "gh",
        &[
            "api",
            &path,
            "--method",
            "PUT",
            "--field",
            "can_approve_pull_request_reviews=true",
        ],
    )?;
    println!("Workflows may now open pull requests in {repository}.");
    Ok(())
}

fn hidden(prompt: &str) -> Result<String, String> {
    rpassword::prompt_password(prompt)
        .map(|text| text.trim().to_owned())
        .map_err(|error| error.to_string())
}

fn ask(prompt: &str) -> Result<String, String> {
    print!("{prompt}");
    std::io::stdout()
        .flush()
        .map_err(|error| error.to_string())?;
    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .map_err(|error| error.to_string())?;
    Ok(answer.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_says_which_sign_in_is_used() {
        let secret = |sign_in: SignIn| Secret {
            name: sign_in.secret().to_owned(),
            updated_at: "2026-12-25T10:00:00Z".to_owned(),
        };
        let none = table(&[]);
        assert_eq!(none.matches("not signed in").count(), 2, "{none}");
        let one = table(&[secret(SignIn::ClaudeSubscription)]);
        assert!(one.contains("signed in 2026-12-25\n"), "{one}");
        let both = table(&[
            secret(SignIn::ClaudeSubscription),
            secret(SignIn::AnthropicKey),
        ]);
        let second = both.lines().nth(1).expect("line");
        assert!(
            second.ends_with("not used while there is one above"),
            "{both}"
        );
    }

    #[test]
    fn the_workflow_is_complete() {
        let root = tempfile::tempdir().expect("root");
        let text = workflow(root.path(), "readme", "/bcode").expect("workflow");
        assert!(text.starts_with("name: \"README accuracy\"\n"), "{text}");
        assert!(text.contains("      job: readme\n"));
        for job in ["review", "mention"] {
            let text = workflow(root.path(), job, "/helper").expect("workflow");
            assert!(text.contains("      name: \"/helper\"\n"), "{text}");
            assert!(!text.contains("NAME"), "{text}");
        }
    }

    #[test]
    fn a_name_is_one_word_with_a_sign() {
        for name in ["", "/", "bcode", "/a b", "/a\"b", "@a/b"] {
            assert!(check_name(Path::new("."), name).is_err(), "{name:?}");
        }
        assert!(check_name(Path::new("."), "/bcode").is_ok());
    }

    #[test]
    fn default_workflow_has_no_schedule_and_uses_safe_defaults() {
        let root = tempfile::tempdir().expect("root");
        let text = workflow(root.path(), "readme", "/bcode").expect("workflow");
        assert_eq!(read_schedule(&text), None);
        assert!(text.contains("packages: ${{ inputs.packages || '' }}\n"));
        assert!(text.contains("all: ${{ inputs.all == true }}\n"));
        assert!(text.contains("guidance: ${{ inputs.guidance || '' }}\n"));
        assert!(text.contains("model: ${{ inputs.model || '' }}\n"));
    }

    #[test]
    fn schedules_can_be_added_changed_and_removed_preserving_customizations() {
        let legacy = "\
name: \"Rustdoc accuracy\"

on:
  workflow_dispatch:
    inputs:
      packages:
        type: string
      all:
        type: boolean

permissions:
  contents: write
  pull-requests: write

jobs:
  agents:
    uses: BSteffaniak/bcode/.github/workflows/agents.yml@master
    with:
      job: rustdoc
      bcode: v1.2.3
      setup: sudo apt-get install -y libssl-dev
      packages: ${{ inputs.packages }}
      all: ${{ inputs.all }}
      guidance: ${{ inputs.guidance }}
      model: ${{ inputs.model }}
    secrets:
      claude-code-oauth-token: ${{ secrets.CLAUDE_CODE_OAUTH_TOKEN }}
      github-token: ${{ secrets.CUSTOM_TOKEN }}
";
        // Add schedule: inserts `on.schedule`, upgrades legacy inputs, preserves setup/secrets.
        let added = set_schedule(legacy, Some("0 6 * * 1")).expect("add");
        assert_eq!(read_schedule(&added).as_deref(), Some("0 6 * * 1"));
        assert!(added.contains("  schedule:\n    - cron: \"0 6 * * 1\"\n  workflow_dispatch:\n"));
        assert!(added.contains("all: ${{ inputs.all == true }}\n"));
        assert!(added.contains("packages: ${{ inputs.packages || '' }}\n"));
        assert!(added.contains("bcode: v1.2.3\n"));
        assert!(added.contains("setup: sudo apt-get install -y libssl-dev\n"));
        assert!(added.contains("github-token: ${{ secrets.CUSTOM_TOKEN }}\n"));

        // Change schedule.
        let changed = set_schedule(&added, Some("30 4 * * *")).expect("change");
        assert_eq!(read_schedule(&changed).as_deref(), Some("30 4 * * *"));
        assert_eq!(changed.matches("schedule:").count(), 1);

        // Add readers and max-packages.
        let with_readers =
            set_with_input(&changed, "readers", Some("\"alice,bob\"")).expect("readers");
        assert_eq!(read_readers(&with_readers), ["alice", "bob"]);
        let with_limit = set_with_input(&with_readers, "max-packages", Some("5")).expect("limit");
        assert!(with_limit.contains("      max-packages: 5\n"));

        // Remove schedule: removes only the `schedule:` block.
        let removed = set_schedule(&with_limit, None).expect("remove");
        assert_eq!(read_schedule(&removed), None);
        assert!(removed.contains("on:\n  workflow_dispatch:\n"));
        assert!(removed.contains("setup: sudo apt-get install -y libssl-dev\n"));
    }

    #[test]
    fn cron_and_schedule_arg_validation() {
        assert_eq!(
            parse_schedule_arg("readme=weekly").expect("weekly"),
            ("readme".to_owned(), Some("0 6 * * 1".to_owned()))
        );
        assert_eq!(
            parse_schedule_arg("security=daily").expect("daily"),
            ("security".to_owned(), Some("0 6 * * *".to_owned()))
        );
        assert_eq!(
            parse_schedule_arg("tests=monthly").expect("monthly"),
            ("tests".to_owned(), Some("0 6 1 * *".to_owned()))
        );
        assert_eq!(
            parse_schedule_arg("readme=off").expect("off"),
            ("readme".to_owned(), None)
        );
        assert_eq!(
            parse_schedule_arg("rustdoc=*/15 0-12 1,15 JAN-DEC MON-FRI").expect("cron"),
            (
                "rustdoc".to_owned(),
                Some("*/15 0-12 1,15 JAN-DEC MON-FRI".to_owned())
            )
        );
        for bad in [
            "readme",
            "review=daily",
            "mention=weekly",
            "../x=daily",
            "readme=* * * *",
            "readme=* * * * * *",
            "readme=60 * * * *",
            "readme=* 24 * * *",
            "readme=* * 0 * *",
            "readme=* * * 13 *",
            "readme=* * * * 8",
            "readme=10-5 * * * *",
            "readme=*/0 * * * *",
        ] {
            assert!(parse_schedule_arg(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn schedule_table_lists_manual_and_scheduled_jobs() {
        let rows = [
            ("readme", None, Vec::new()),
            ("rustdoc", Some("0 6 * * 1".to_owned()), Vec::new()),
            (
                "security",
                Some("0 6 * * 1".to_owned()),
                vec!["alice".to_owned(), "bob".to_owned()],
            ),
        ];
        let text = schedule_table(&rows);
        assert!(text.contains("1. readme"), "{text}");
        assert!(text.contains("manual only"), "{text}");
        assert!(text.contains("0 6 * * 1 (readers: alice, bob)"), "{text}");
    }

    #[test]
    fn multi_repo_schedule_update_preserves_each_repos_readers_and_requires_missing_ones() {
        let root = tempfile::tempdir().expect("root");
        let base = workflow(root.path(), "security", "/bcode").expect("workflow");
        let repo_a = set_with_input(&base, "readers", Some("\"alice\"")).expect("repo a");
        let repo_b = set_with_input(&base, "readers", Some("\"bob\"")).expect("repo b");

        // Blank reader override keeps each repository's own readers intact.
        let updates = plan_schedule_updates(
            &[
                ("org/repo-a".to_owned(), repo_a.clone(), Some("sha1".into())),
                ("org/repo-b".to_owned(), repo_b, Some("sha2".into())),
            ],
            "security",
            true,
            Some("0 6 * * 1"),
            &[],
            None,
        )
        .expect("updates");
        assert_eq!(read_readers(&updates[0].updated), ["alice"]);
        assert_eq!(read_readers(&updates[1].updated), ["bob"]);
        assert_eq!(
            read_schedule(&updates[0].updated).as_deref(),
            Some("0 6 * * 1")
        );
        assert_eq!(
            read_schedule(&updates[1].updated).as_deref(),
            Some("0 6 * * 1")
        );

        // If any repository lacks readers, the entire batch fails before writing.
        let err = plan_schedule_updates(
            &[
                ("org/repo-a".to_owned(), repo_a, Some("sha1".into())),
                ("org/repo-c".to_owned(), base.clone(), Some("sha3".into())),
            ],
            "security",
            true,
            Some("0 6 * * 1"),
            &[],
            None,
        )
        .err()
        .expect("must fail when repo-c has no readers");
        assert!(err.contains("org/repo-c"), "{err}");

        // Removing a schedule works even when no readers are configured.
        let removed = plan_schedule_updates(
            &[("org/repo-c".to_owned(), base, Some("sha3".into()))],
            "security",
            true,
            None,
            &[],
            None,
        )
        .expect("remove schedule");
        assert_eq!(read_schedule(&removed[0].updated), None);
    }

    #[test]
    fn schedule_edits_target_only_the_agents_job_and_reject_ambiguity() {
        let with_setup_job = "\
name: \"Security fixes\"

on:
  workflow_dispatch:
    inputs:
      packages:
        type: string
      all:
        type: boolean

jobs:
  prepare:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@v7
        with:
          fetch-depth: 0
          readers: \"wrong-reader\"
          all: ${{ inputs.all }}
  run-agents:
    needs: prepare
    uses: BSteffaniak/bcode/.github/workflows/agents.yml@master
    with:
      job: security
      bcode: master
      packages: ${{ inputs.packages }}
      all: ${{ inputs.all }}
    secrets:
      claude-code-oauth-token: ${{ secrets.CLAUDE_CODE_OAUTH_TOKEN }}
";
        // Reads only from the reusable agents call, ignoring `prepare`'s `with:`.
        assert_eq!(read_readers(with_setup_job), Vec::<String>::new());

        let scheduled = set_schedule(with_setup_job, Some("0 6 * * 1")).expect("schedule");
        let with_readers =
            set_with_input(&scheduled, "readers", Some("\"alice\"")).expect("readers");
        let with_limit =
            set_with_input(&with_readers, "max-packages", Some("5")).expect("max-packages");

        assert_eq!(read_readers(&with_limit), ["alice"]);
        // The `prepare` job's `with:` block was not modified.
        let (before_agents, after_agents) = with_limit
            .split_once("  run-agents:\n")
            .expect("run-agents");
        assert!(before_agents.contains("          readers: \"wrong-reader\"\n"));
        assert!(before_agents.contains("          all: ${{ inputs.all }}\n"));
        assert!(!before_agents.contains("max-packages:"));
        // The `run-agents` job received `readers`, `max-packages`, and upgraded `all`.
        assert!(after_agents.contains("      readers: \"alice\"\n"));
        assert!(after_agents.contains("      max-packages: 5\n"));
        assert!(after_agents.contains("      all: ${{ inputs.all == true }}\n"));

        // Ambiguous workflow with two reusable agents calls is rejected before writing.
        let ambiguous = "\
name: \"Both\"

on:
  workflow_dispatch:

jobs:
  one:
    uses: ./.github/workflows/agents.yml
    with:
      job: readme
  two:
    uses: BSteffaniak/bcode/.github/workflows/agents.yml@master
    with:
      job: rustdoc
";
        let err = set_schedule(ambiguous, Some("0 6 * * 1")).expect_err("ambiguous schedule");
        assert!(err.contains("multiple jobs"), "{err}");
        let err = set_with_input(ambiguous, "max-packages", Some("4")).expect_err("ambiguous with");
        assert!(err.contains("multiple jobs"), "{err}");

        // Workflow with no reusable agents call is also rejected.
        let no_agents = "\
name: \"Other\"

on:
  workflow_dispatch:

jobs:
  build:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@v7
        with:
          fetch-depth: 0
";
        assert!(set_with_input(no_agents, "readers", Some("\"alice\"")).is_err());
    }
}
