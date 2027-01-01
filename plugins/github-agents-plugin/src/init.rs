//! Getting a repository ready: its workflows, and what their agents sign in with.
use crate::{
    git::{output, run},
    job::{self, Job},
    plan::parse_readers,
    reply::{github::Gh, mention::is_taken},
};
use clap::ValueEnum;
use serde::Deserialize;
use std::{
    io::{BufRead, IsTerminal as _, Write as _},
    path::Path,
};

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

struct Env<'env> {
    gh: &'env str,
    input: &'env mut dyn BufRead,
    interactive_tty: bool,
}

impl Env<'_> {
    fn ask(&mut self, prompt: &str) -> Result<Option<String>, String> {
        print!("{prompt}");
        std::io::stdout()
            .flush()
            .map_err(|error| error.to_string())?;
        let mut answer = String::new();
        let bytes = self
            .input
            .read_line(&mut answer)
            .map_err(|error| error.to_string())?;
        if bytes == 0 {
            return Ok(None);
        }
        Ok(Some(answer.trim().to_owned()))
    }

    fn ask_or_empty(&mut self, prompt: &str) -> Result<String, String> {
        Ok(self.ask(prompt)?.unwrap_or_default())
    }
}

/// Adds the workflows that the repository lacks, updates schedules, changes its sign-ins and, if
/// the user agrees, lets workflows open pull requests. What is right already stays as it is, so
/// this can run again at any time.
pub fn init(
    root: &Path,
    repositories: Vec<String>,
    jobs: &[String],
    name: &str,
    changes: &Changes,
) -> Result<(), String> {
    let stdin = std::io::stdin();
    let interactive_tty = stdin.is_terminal();
    let mut locked = stdin.lock();
    let mut env = Env {
        gh: "gh",
        input: &mut locked,
        interactive_tty,
    };
    let result = init_with(root, repositories, jobs, name, changes, &mut env);
    drop(locked);
    result
}

fn init_with(
    root: &Path,
    mut repositories: Vec<String>,
    jobs: &[String],
    name: &str,
    changes: &Changes,
    env: &mut Env<'_>,
) -> Result<(), String> {
    if repositories.is_empty() {
        let own = output(
            root,
            env.gh,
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
    let repositories = deduplicate_repositories(repositories)?;
    let explicit_jobs = normalize_jobs(jobs)?;
    check_name_with(root, name, env.gh)?;
    let loaded_schedules = validate_schedule_changes(root, changes)?;
    let interactive =
        changes.sign_in.is_empty() && changes.sign_out.is_empty() && changes.schedules.is_empty();
    if explicit_jobs.is_empty() && loaded_schedules.is_empty() {
        for repository in &repositories {
            for job in job::bundled_names() {
                add_workflow(root, repository, job, name, env.gh)?;
            }
            for (job, _, does) in REPLIES {
                offer(root, repository, job, name, does, env)?;
            }
        }
    } else {
        apply_explicit_workflows(
            root,
            &repositories,
            &explicit_jobs,
            &loaded_schedules,
            changes,
            name,
            env.gh,
        )?;
    }
    if loaded_schedules.is_empty() && interactive {
        let schedule_jobs: Vec<String> = if explicit_jobs.is_empty() {
            job::bundled_names().map(str::to_owned).collect()
        } else {
            explicit_jobs
                .iter()
                .filter(|job| !is_reply_job(job))
                .cloned()
                .collect()
        };
        if !schedule_jobs.is_empty() {
            choose_schedules(root, &repositories, &schedule_jobs, name, env)?;
        }
    }
    if interactive {
        choose(root, &repositories, env)?;
    } else {
        for sign_in in &changes.sign_out {
            leave(root, &repositories, *sign_in, env.gh)?;
        }
        for sign_in in &changes.sign_in {
            enter(root, &repositories, *sign_in, env.gh)?;
        }
    }
    let enabling_or_setup = interactive
        || !explicit_jobs.is_empty()
        || !changes.sign_in.is_empty()
        || changes.schedules.iter().any(|(_, cron)| cron.is_some());
    if enabling_or_setup {
        for repository in &repositories {
            allow_pull_requests(root, repository, env)?;
        }
    }
    Ok(())
}

fn deduplicate_repositories(repositories: Vec<String>) -> Result<Vec<String>, String> {
    let mut seen = std::collections::BTreeSet::new();
    let mut unique = Vec::with_capacity(repositories.len());
    for raw in repositories {
        let trimmed = raw.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            return Err("repository name cannot be empty".to_owned());
        }
        if seen.insert(trimmed.to_ascii_lowercase()) {
            unique.push(trimmed.to_owned());
        }
    }
    Ok(unique)
}

fn normalize_jobs(jobs: &[String]) -> Result<Vec<String>, String> {
    let mut seen = std::collections::BTreeSet::new();
    let mut unique = Vec::with_capacity(jobs.len());
    for raw in jobs {
        let job = raw.trim();
        if job.is_empty() || !job::is_name(job) {
            return Err(format!("`{job}` cannot be the name of a job"));
        }
        if seen.insert(job.to_owned()) {
            unique.push(job.to_owned());
        }
    }
    Ok(unique)
}

enum PlannedJobAction {
    Keep {
        repository: String,
        job: String,
    },
    Add {
        repository: String,
        job: String,
        content: String,
    },
}

fn apply_explicit_workflows(
    root: &Path,
    repositories: &[String],
    explicit_jobs: &[String],
    loaded_schedules: &[ValidatedSchedule<'_>],
    changes: &Changes,
    name: &str,
    gh: &str,
) -> Result<(), String> {
    // Prepare and validate every explicit job addition and every requested schedule across all
    // jobs and repositories before issuing any workflow write, so a failed command never leaves
    // partial automation enabled and overlapping `--jobs` + `--schedule` targets write once.
    let scheduled_jobs: std::collections::BTreeSet<&str> =
        loaded_schedules.iter().map(|entry| entry.job).collect();
    let explicit_job_set: std::collections::BTreeSet<&str> =
        explicit_jobs.iter().map(String::as_str).collect();
    let job_actions =
        prepare_job_additions(root, repositories, explicit_jobs, &scheduled_jobs, name, gh)?;
    let mut prepared_schedules = Vec::with_capacity(loaded_schedules.len());
    for entry in loaded_schedules {
        let scoped_readers: &[String] = if entry.cron.is_some() && entry.confidential {
            &changes.readers
        } else {
            &[]
        };
        let scoped_max_packages = entry.cron.and(changes.max_packages);
        let create_if_missing = entry.cron.is_some() || explicit_job_set.contains(entry.job);
        prepared_schedules.push(prepare_schedule_updates(
            root,
            repositories,
            entry.job,
            entry.confidential,
            entry.cron,
            create_if_missing,
            scoped_readers,
            scoped_max_packages,
            name,
            gh,
        )?);
    }
    commit_job_additions(root, &job_actions, gh)?;
    for batch in &prepared_schedules {
        commit_schedule_updates(root, batch, gh)?;
    }
    Ok(())
}

fn prepare_job_additions(
    root: &Path,
    repositories: &[String],
    jobs: &[String],
    scheduled_jobs: &std::collections::BTreeSet<&str>,
    name: &str,
    gh: &str,
) -> Result<Vec<PlannedJobAction>, String> {
    let mut actions = Vec::new();
    for job in jobs {
        if scheduled_jobs.contains(job.as_str()) {
            continue;
        }
        let mut content: Option<String> = None;
        for repository in repositories {
            if has_workflow(root, repository, job, gh)? {
                actions.push(PlannedJobAction::Keep {
                    repository: repository.clone(),
                    job: job.clone(),
                });
            } else {
                let text = if let Some(text) = content.as_ref() {
                    text.clone()
                } else {
                    let rendered = workflow(root, job, name)?;
                    content = Some(rendered.clone());
                    rendered
                };
                actions.push(PlannedJobAction::Add {
                    repository: repository.clone(),
                    job: job.clone(),
                    content: text,
                });
            }
        }
    }
    Ok(actions)
}

fn commit_job_additions(root: &Path, actions: &[PlannedJobAction], gh: &str) -> Result<(), String> {
    for action in actions {
        match action {
            PlannedJobAction::Keep { repository, job } => {
                println!("Kept .github/workflows/agents-{job}.yml in {repository} as it is.");
            }
            PlannedJobAction::Add {
                repository,
                job,
                content,
            } => {
                write_workflow(
                    root,
                    repository,
                    job,
                    content,
                    None,
                    // It changes nothing that is worth testing.
                    &format!("Add the workflow agents-{job} [skip ci]"),
                    gh,
                )?;
                println!("Added .github/workflows/agents-{job}.yml to {repository}.");
            }
        }
    }
    Ok(())
}

struct ValidatedSchedule<'a> {
    job: &'a str,
    cron: Option<&'a str>,
    confidential: bool,
}

fn validate_schedule_changes<'a>(
    root: &Path,
    changes: &'a Changes,
) -> Result<Vec<ValidatedSchedule<'a>>, String> {
    let mut seen = std::collections::BTreeSet::new();
    let mut validated = Vec::with_capacity(changes.schedules.len());
    for (job, cron) in &changes.schedules {
        let job = job.trim();
        if job.is_empty() || !job::is_name(job) {
            return Err(format!("`{job}` cannot be the name of a job"));
        }
        if is_reply_job(job) {
            return Err(format!("`{job}` runs on GitHub events, not on a schedule"));
        }
        if !seen.insert(job) {
            return Err(format!("duplicate `--schedule` entry for `{job}`"));
        }
        // Only enabling/updating a schedule requires a local job definition; removing a schedule
        // (`off`) must still work after a custom `.github/agents/<job>.toml` has been deleted.
        let confidential = if cron.is_some() {
            let loaded = Job::load(root, job)?;
            job::ensure_scheduled_confidentiality(root, job, &loaded)?;
            loaded.confidential
        } else {
            false
        };
        validated.push(ValidatedSchedule {
            job,
            cron: cron.as_deref(),
            confidential,
        });
    }
    let has_enabled = validated.iter().any(|entry| entry.cron.is_some());
    let has_enabled_confidential = validated
        .iter()
        .any(|entry| entry.cron.is_some() && entry.confidential);
    if !changes.readers.is_empty() && !has_enabled_confidential {
        return Err(
            "`--readers` applies only when enabling a confidential schedule (such as \
             `--schedule security=weekly`)"
                .to_owned(),
        );
    }
    if changes.max_packages.is_some() && !has_enabled {
        return Err(
            "`--max-packages` applies only when enabling a schedule (such as \
             `--schedule readme=weekly`)"
                .to_owned(),
        );
    }
    Ok(validated)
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

/// Validates a five-field GitHub Actions UTC cron expression (including GitHub Actions'
/// 5-minute minimum effective interval) and returns its normalized form.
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
        ("day of week", 0, 6, &DAYS),
    ];
    let fields: Vec<&str> = expr.split_ascii_whitespace().collect();
    if fields.len() != 5 {
        return Err(format!(
            "`{expr}` is not a 5-field UTC cron expression (e.g. `0 6 * * 1`, `daily`, `weekly`, \
             or `off`)"
        ));
    }
    let mut expanded = Vec::with_capacity(5);
    for (field, (label, min, max, names)) in fields.iter().zip(SPECS) {
        expanded.push(parse_cron_field(field, min, max, names, label)?);
    }
    let [
        (minutes, _),
        (hours, _),
        (month_days, any_month_day),
        (months, _),
        (weekdays, any_weekday),
    ] = expanded.as_slice()
    else {
        unreachable!("validated 5 cron fields");
    };
    let Some(min_gap) = cron_min_interval_minutes(
        minutes,
        hours,
        month_days,
        *any_month_day,
        months,
        weekdays,
        *any_weekday,
    ) else {
        return Err(format!("`{expr}` matches no valid calendar date"));
    };
    if min_gap < 5 {
        return Err(format!(
            "`{expr}` runs every {min_gap} minute(s) at its shortest interval, which is below \
             GitHub Actions' 5-minute minimum"
        ));
    }
    Ok(fields.join(" "))
}

fn parse_cron_field(
    field: &str,
    min: u8,
    max: u8,
    names: &[&str],
    label: &str,
) -> Result<(std::collections::BTreeSet<u8>, bool), String> {
    let mut values = std::collections::BTreeSet::new();
    let is_star = field == "*" || field.starts_with("*/");
    for item in field.split(',') {
        if item.is_empty() {
            return Err(format!("empty entry in cron {label} field `{field}`"));
        }
        let (base, step) = match item.split_once('/') {
            Some((base, step)) => {
                let parsed: u8 = step.parse().map_err(|_| {
                    format!("invalid step `{step}` in cron {label} field `{field}`")
                })?;
                if parsed == 0 {
                    return Err(format!(
                        "step must be at least 1 in cron {label} field `{field}`"
                    ));
                }
                (base, Some(parsed))
            }
            None => (item, None),
        };
        let (range_start, range_end) = if base == "*" {
            (min, max)
        } else if let Some((start, end)) = base.split_once('-') {
            let start = parse_cron_value(start, min, max, names, label)?;
            let end = parse_cron_value(end, min, max, names, label)?;
            if start > end {
                return Err(format!(
                    "range `{base}` is reversed in cron {label} field `{field}`"
                ));
            }
            (start, end)
        } else {
            let value = parse_cron_value(base, min, max, names, label)?;
            if step.is_some() {
                (value, max)
            } else {
                (value, value)
            }
        };
        let stride = u16::from(step.unwrap_or(1));
        let mut current = u16::from(range_start);
        while current <= u16::from(range_end) {
            if let Ok(val) = u8::try_from(current) {
                values.insert(val);
            }
            current += stride;
        }
    }
    Ok((values, is_star))
}

/// Computes the shortest effective interval (in minutes) between any two consecutive firing times
/// of a validated 5-field cron schedule, accounting for within-hour lists/ranges, hour-boundary
/// wraparound, and midnight wraparound across consecutive matching calendar days.
fn cron_min_interval_minutes(
    minutes: &std::collections::BTreeSet<u8>,
    hours: &std::collections::BTreeSet<u8>,
    month_days: &std::collections::BTreeSet<u8>,
    any_month_day: bool,
    months: &std::collections::BTreeSet<u8>,
    weekdays: &std::collections::BTreeSet<u8>,
    any_weekday: bool,
) -> Option<u32> {
    let date_matches = |month: u8, day: u8, weekday: u8| -> bool {
        if !months.contains(&month) {
            return false;
        }
        if !any_month_day && !any_weekday {
            month_days.contains(&day) || weekdays.contains(&weekday)
        } else {
            month_days.contains(&day) && weekdays.contains(&weekday)
        }
    };
    let mut any_date = false;
    let mut has_consecutive_days = false;
    for leap in [false, true] {
        let month_lengths = [
            31u8,
            if leap { 29 } else { 28 },
            31,
            30,
            31,
            30,
            31,
            31,
            30,
            31,
            30,
            31,
        ];
        for start_weekday in 0u8..7 {
            let mut weekday = start_weekday;
            let mut prev_matched = false;
            for (idx, &days_in_month) in month_lengths.iter().enumerate() {
                let month = u8::try_from(idx + 1).unwrap_or(12);
                for day in 1..=days_in_month {
                    let matched = date_matches(month, day, weekday);
                    if matched {
                        any_date = true;
                        if prev_matched {
                            has_consecutive_days = true;
                        }
                    }
                    prev_matched = matched;
                    weekday = (weekday + 1) % 7;
                }
            }
            if prev_matched && date_matches(1, 1, weekday) {
                has_consecutive_days = true;
            }
        }
    }
    if !any_date {
        return None;
    }
    let first_min = *minutes.first()?;
    let last_min = *minutes.last()?;
    let first_hour = *hours.first()?;
    let last_hour = *hours.last()?;
    let mut min_gap = u32::MAX;
    let mut prev_min: Option<u8> = None;
    for &minute in minutes {
        if let Some(prev) = prev_min {
            min_gap = min_gap.min(u32::from(minute - prev));
        }
        prev_min = Some(minute);
    }
    let mut prev_hour: Option<u8> = None;
    for &hour in hours {
        if let Some(prev) = prev_hour {
            let gap = u32::from(hour - prev) * 60 + u32::from(first_min) - u32::from(last_min);
            min_gap = min_gap.min(gap);
        }
        prev_hour = Some(hour);
    }
    if has_consecutive_days {
        let gap = (24 - u32::from(last_hour) + u32::from(first_hour)) * 60 + u32::from(first_min)
            - u32::from(last_min);
        min_gap = min_gap.min(gap);
    }
    Some(min_gap)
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
        if label == "day of week" && value == 7 {
            return Err(format!(
                "`{token}` is out of range ({min}..={max}) for cron {label}; use `0` or `SUN` \
                 for Sunday"
            ));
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
    env: &mut Env<'_>,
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
                let state = match read_workflow(root, repository, job, env.gh)? {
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
        let answer = env.ask_or_empty(question)?;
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
        let choice = env.ask_or_empty(&prompt)?;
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
        let confidential = cron.is_some()
            && match Job::load(root, job).and_then(|loaded| {
                job::ensure_scheduled_confidentiality(root, job, &loaded)?;
                Ok(loaded.confidential)
            }) {
                Ok(confidential) => confidential,
                Err(error) => {
                    println!("{error}");
                    continue;
                }
            };
        let readers = if cron.is_some() && confidential {
            match prompt_confidential_readers(root, repositories, job, env)? {
                Some(parsed) => parsed,
                None => continue,
            }
        } else {
            Vec::new()
        };
        if let Err(error) = apply_schedule(
            root,
            repositories,
            job,
            confidential,
            cron.as_deref(),
            &readers,
            None,
            name,
            env.gh,
        ) {
            println!("{error}");
        }
    }
}

fn prompt_confidential_readers(
    root: &Path,
    repositories: &[String],
    job: &str,
    env: &mut Env<'_>,
) -> Result<Option<Vec<String>>, String> {
    let hint = if let [only] = repositories {
        let existing = read_workflow(root, only, job, env.gh)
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
    let input = env.ask_or_empty(&format!(
        "GitHub logins who may read unfixed `{job}` findings (comma-separated, required for every \
         scheduled run){hint}: "
    ))?;
    if input.is_empty() {
        return Ok(Some(Vec::new()));
    }
    match parse_readers(&[input]) {
        Ok(parsed) => Ok(Some(parsed)),
        Err(error) => {
            println!("{error}");
            Ok(None)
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
    if cron.is_none() && (!readers_override.is_empty() || max_packages.is_some()) {
        return Err(format!(
            "cannot apply `--readers` or `--max-packages` while removing the schedule for `{job}`"
        ));
    }
    if cron.is_some() && job == "security" && !confidential {
        return Err(
            "Job `security` cannot run on a schedule with `confidential = false`; set \
             `confidential = true` in `.github/agents/security.toml` so unfixed findings are \
             encrypted for `readers`."
                .to_owned(),
        );
    }
    if !confidential && !readers_override.is_empty() {
        return Err(format!(
            "`--readers` applies only to confidential jobs, not `{job}`"
        ));
    }
    let mut planned = Vec::with_capacity(entries.len());
    for (repository, yaml, sha) in entries {
        let existing_readers = read_readers(yaml);
        let preexisting_readers = has_preexisting_readers(yaml);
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
        let mut updated = set_schedule(yaml, Some(job), cron)?;
        if !readers_override.is_empty() {
            let quoted = serde_json::to_string(&readers_override.join(","))
                .map_err(|error| error.to_string())?;
            let value = if cron.is_some() && !preexisting_readers {
                format!("{quoted} # {SCHEDULE_READERS_TEXT}")
            } else {
                quoted
            };
            updated = set_with_input(&updated, Some(job), "readers", Some(&value))?;
        }
        if let Some(limit) = max_packages {
            let value = limit.to_string();
            updated = set_with_input(&updated, Some(job), "max-packages", Some(&value))?;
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

struct PreparedScheduleBatch<'a> {
    job: &'a str,
    cron: Option<&'a str>,
    missing: Vec<String>,
    updates: Vec<PlannedWorkflowUpdate>,
}

#[allow(clippy::too_many_arguments)]
fn prepare_schedule_updates<'a>(
    root: &Path,
    repositories: &[String],
    job: &'a str,
    confidential: bool,
    cron: Option<&'a str>,
    create_if_missing: bool,
    readers: &[String],
    max_packages: Option<usize>,
    name: &str,
    gh: &str,
) -> Result<PreparedScheduleBatch<'a>, String> {
    let mut entries = Vec::with_capacity(repositories.len());
    let mut missing = Vec::new();
    for repository in repositories {
        let existing = read_workflow(root, repository, job, gh)?;
        let (yaml, sha) = match existing {
            Some((yaml, sha)) => (yaml, Some(sha)),
            None if !create_if_missing => {
                missing.push(repository.clone());
                continue;
            }
            None => (workflow(root, job, name)?, None),
        };
        entries.push((repository.clone(), yaml, sha));
    }
    let updates = plan_schedule_updates(&entries, job, confidential, cron, readers, max_packages)?;
    Ok(PreparedScheduleBatch {
        job,
        cron,
        missing,
        updates,
    })
}

fn commit_schedule_updates(
    root: &Path,
    batch: &PreparedScheduleBatch<'_>,
    gh: &str,
) -> Result<(), String> {
    let job = batch.job;
    let cron = batch.cron;
    for repository in &batch.missing {
        println!("No .github/workflows/agents-{job}.yml in {repository}; nothing to remove.");
    }
    for update in &batch.updates {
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
            gh,
        )?;
        match (update.sha.is_some(), cron) {
            (_, Some(expr)) => println!(
                "Scheduled .github/workflows/agents-{job}.yml in {repository} ({expr} UTC)."
            ),
            (false, None) => println!("Added .github/workflows/agents-{job}.yml to {repository}."),
            (true, None) => println!(
                "Removed schedule from .github/workflows/agents-{job}.yml in {repository}."
            ),
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_schedule(
    root: &Path,
    repositories: &[String],
    job: &str,
    confidential: bool,
    cron: Option<&str>,
    readers: &[String],
    max_packages: Option<usize>,
    name: &str,
    gh: &str,
) -> Result<(), String> {
    let batch = prepare_schedule_updates(
        root,
        repositories,
        job,
        confidential,
        cron,
        cron.is_some(),
        readers,
        max_packages,
        name,
        gh,
    )?;
    commit_schedule_updates(root, &batch, gh)
}

/// Shows the sign-ins and changes them, in all of the repositories alike, until the user is done.
fn choose(root: &Path, repositories: &[String], env: &mut Env<'_>) -> Result<(), String> {
    let question = if repositories.len() > 1 {
        "Number to change in all of them, or Enter when done: "
    } else {
        "Number to change, or Enter when done: "
    };
    loop {
        let mut there = Vec::new();
        for repository in repositories {
            let secrets = secrets(root, repository, env.gh)?;
            println!(
                "\n{repository}: what its agents sign in with\n{}",
                table(&secrets)
            );
            there.extend(secrets);
        }
        let answer = env.ask_or_empty(question)?;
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
            match env
                .ask_or_empty("r to replace it, d to sign out, or Enter to keep it: ")?
                .as_str()
            {
                "r" => enter(root, repositories, chosen, env.gh),
                "d" => leave(root, repositories, chosen, env.gh),
                _ => Ok(()),
            }
        } else {
            enter(root, repositories, chosen, env.gh)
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

fn secrets(root: &Path, repository: &str, gh: &str) -> Result<Vec<Secret>, String> {
    let text = output(
        root,
        gh,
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

fn enter(root: &Path, repositories: &[String], sign_in: SignIn, gh: &str) -> Result<(), String> {
    let value = sign_in.obtain()?;
    if value.is_empty() {
        return Err("Nothing was given, so nothing changed.".to_owned());
    }
    for repository in repositories {
        run(
            root,
            gh,
            &["secret", "set", sign_in.secret(), "--repo", repository],
            Some(&value),
        )?;
        println!("{repository} has the secret {}.", sign_in.secret());
    }
    Ok(())
}

fn leave(root: &Path, repositories: &[String], sign_in: SignIn, gh: &str) -> Result<(), String> {
    for repository in repositories {
        if secrets(root, repository, gh)?
            .iter()
            .any(|secret| secret.name == sign_in.secret())
        {
            output(
                root,
                gh,
                &["secret", "delete", sign_in.secret(), "--repo", repository],
            )?;
        }
        println!("{repository} has no secret {}.", sign_in.secret());
    }
    println!("What it held stays valid until you revoke it where you made it.");
    Ok(())
}

/// Refuses a name that would notify somebody each time, or that is none.
#[cfg(test)]
fn check_name(root: &Path, name: &str) -> Result<(), String> {
    check_name_with(root, name, "gh")
}

fn check_name_with(root: &Path, name: &str, gh: &str) -> Result<(), String> {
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
        let token = output(root, gh, &["auth", "token"])?.trim().to_owned();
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

fn has_workflow(root: &Path, repository: &str, job: &str, gh: &str) -> Result<bool, String> {
    match output(
        root,
        gh,
        &["api", &workflow_path(repository, job), "--silent"],
    ) {
        Ok(_) => Ok(true),
        Err(error) if error.contains("404") => Ok(false),
        Err(error) => Err(error),
    }
}

/// Whether the workflow is there already. It stays as it is then, which the user is told.
fn is_kept(root: &Path, repository: &str, job: &str, gh: &str) -> Result<bool, String> {
    let is_there = has_workflow(root, repository, job, gh)?;
    if is_there {
        println!("Kept .github/workflows/agents-{job}.yml in {repository} as it is.");
    }
    Ok(is_there)
}

/// Adds a job that starts by itself, if the user wants it.
fn offer(
    root: &Path,
    repository: &str,
    job: &str,
    name: &str,
    does: &str,
    env: &mut Env<'_>,
) -> Result<(), String> {
    if is_kept(root, repository, job, env.gh)? {
        return Ok(());
    }
    let answer = env.ask_or_empty(&format!(
        "Shall agents in {repository} {does}? They start by themselves and use its sign-in, up to 20 \
         times a day. [y/N] "
    ))?;
    if matches!(answer.to_lowercase().as_str(), "y" | "yes") {
        add_workflow(root, repository, job, name, env.gh)?;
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
    gh: &str,
) -> Result<Option<(String, String)>, String> {
    let text = match output(root, gh, &["api", &workflow_path(repository, job)]) {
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
    gh: &str,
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
    output(root, gh, &args)?;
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
    let Ok(agents_job) = find_agents_job(&lines) else {
        return Vec::new();
    };
    let Some((key_idx, _)) = find_block(
        &lines,
        agents_job.with_start + 1,
        agents_job.with_end,
        agents_job.item_indent,
        "readers:",
    ) else {
        return Vec::new();
    };
    let Some((_, raw)) = lines[key_idx].split_once("readers:") else {
        return Vec::new();
    };
    let value = unquote_yaml(raw);
    parse_readers(&[value]).unwrap_or_default()
}

/// Adds, replaces, or removes the `on.schedule` block in a workflow YAML without touching user
/// customizations. Verifies the workflow targets the intended Bcode agents caller and job,
/// rejects unrelated sibling jobs when enabling a schedule, and validates the resulting YAML.
pub fn set_schedule(
    yaml: &str,
    expected_job: Option<&str>,
    cron: Option<&str>,
) -> Result<String, String> {
    let trailing_newline = yaml.ends_with('\n');
    let mut lines: Vec<String> = yaml.lines().map(str::to_owned).collect();
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let agents_job = find_agents_job(&refs)?;
    verify_expected_job(&agents_job, expected_job)?;
    if cron.is_some() && !agents_job.sibling_jobs.is_empty() {
        return Err(format!(
            "workflow has other job(s) ({}) that would also run on a schedule; edit it by hand",
            agents_job.sibling_jobs.join(", ")
        ));
    }
    let Some((on_start, on_end)) = find_top_section(&refs, "on:") else {
        return Err("workflow has no `on:` section".to_owned());
    };
    let on_rest = refs[on_start]
        .strip_prefix("on:")
        .unwrap_or_default()
        .trim();
    if !on_rest.is_empty() && !on_rest.starts_with('#') {
        return Err("workflow uses an inline `on:` form; edit it by hand".to_owned());
    }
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
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let updated_job = find_agents_job(&refs)?;
    if cron.is_some() {
        ensure_schedule_ready_inputs(&mut lines, &updated_job);
    } else {
        remove_auto_schedule_inputs(&mut lines, &updated_job);
    }
    let mut out = lines.join("\n");
    if trailing_newline {
        out.push('\n');
    }
    let expected = cron.map_or(ExpectedSchedule::Absent, ExpectedSchedule::Cron);
    validate_workflow_yaml(&out, expected)?;
    Ok(out)
}

/// Sets or removes a single key under the reusable agents job's `with:` section, verifying the
/// caller, expected job name, and resulting YAML.
pub fn set_with_input(
    yaml: &str,
    expected_job: Option<&str>,
    key: &str,
    value: Option<&str>,
) -> Result<String, String> {
    let trailing_newline = yaml.ends_with('\n');
    let mut lines: Vec<String> = yaml.lines().map(str::to_owned).collect();
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let agents_job = find_agents_job(&refs)?;
    verify_expected_job(&agents_job, expected_job)?;
    let prefix = format!("{key}:");
    let spaces = " ".repeat(agents_job.item_indent);
    let existing = find_block(
        &refs,
        agents_job.with_start + 1,
        agents_job.with_end,
        agents_job.item_indent,
        &prefix,
    );
    match (existing, value) {
        (Some((start, end)), Some(val)) => {
            lines.splice(start..end, [format!("{spaces}{key}: {val}")]);
        }
        (Some((start, end)), None) => {
            lines.drain(start..end);
        }
        (None, Some(val)) => {
            let insert_at = find_block(
                &refs,
                agents_job.with_start + 1,
                agents_job.with_end,
                agents_job.item_indent,
                "packages:",
            )
            .map_or(agents_job.with_end, |(start, _)| start);
            lines.insert(insert_at, format!("{spaces}{key}: {val}"));
        }
        (None, None) => {}
    }
    let mut out = lines.join("\n");
    if trailing_newline {
        out.push('\n');
    }
    validate_workflow_yaml(&out, ExpectedSchedule::Any)?;
    Ok(out)
}

const SCHEDULE_GUARD_TEXT: &str = "requires schedule-capable agents.yml";
const SCHEDULE_READERS_TEXT: &str = "added for schedule";

fn ensure_schedule_ready_inputs(lines: &mut Vec<String>, updated_job: &AgentsJob) {
    for line in &mut lines[updated_job.with_start + 1..updated_job.with_end] {
        upgrade_dispatch_input(line);
    }
    // Always pass `max-packages` on scheduled callers so workflows pinned to a pre-schedule
    // reusable `agents.yml` fail closed on the unknown `workflow_call` input rather than silently
    // bypassing the package cap and open-PR guard. Mark the auto-inserted line so disabling the
    // schedule removes only the guard while preserving user settings.
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    if find_block(
        &refs,
        updated_job.with_start + 1,
        updated_job.with_end,
        updated_job.item_indent,
        "max-packages:",
    )
    .is_none()
    {
        let spaces = " ".repeat(updated_job.item_indent);
        let insert_at = find_block(
            &refs,
            updated_job.with_start + 1,
            updated_job.with_end,
            updated_job.item_indent,
            "packages:",
        )
        .map_or(updated_job.with_end, |(start, _)| start);
        lines.insert(
            insert_at,
            format!("{spaces}max-packages: 0 # {SCHEDULE_GUARD_TEXT}"),
        );
    }
}

fn remove_auto_schedule_inputs(lines: &mut Vec<String>, updated_job: &AgentsJob) {
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let mut to_remove = Vec::new();
    for (prefix, predicate) in [
        ("max-packages:", is_auto_schedule_guard as fn(&str) -> bool),
        ("readers:", is_auto_schedule_readers as fn(&str) -> bool),
    ] {
        if let Some((start, end)) = find_block(
            &refs,
            updated_job.with_start + 1,
            updated_job.with_end,
            updated_job.item_indent,
            prefix,
        ) && end == start + 1
            && predicate(refs[start])
        {
            to_remove.push(start);
        }
    }
    to_remove.sort_unstable();
    for idx in to_remove.into_iter().rev() {
        lines.remove(idx);
    }
}

fn is_auto_schedule_guard(line: &str) -> bool {
    let Some((_, rest)) = line.split_once("max-packages:") else {
        return false;
    };
    let Some((value, comment)) = rest.split_once('#') else {
        return false;
    };
    value.trim() == "0" && comment.trim() == SCHEDULE_GUARD_TEXT
}

fn is_auto_schedule_readers(line: &str) -> bool {
    let Some((_, rest)) = line.split_once("readers:") else {
        return false;
    };
    let Some((_, comment)) = rest.rsplit_once('#') else {
        return false;
    };
    comment.trim() == SCHEDULE_READERS_TEXT
}

fn has_preexisting_readers(yaml: &str) -> bool {
    let lines: Vec<&str> = yaml.lines().collect();
    let Ok(agents_job) = find_agents_job(&lines) else {
        return false;
    };
    let Some((start, end)) = find_block(
        &lines,
        agents_job.with_start + 1,
        agents_job.with_end,
        agents_job.item_indent,
        "readers:",
    ) else {
        return false;
    };
    !(end == start + 1 && is_auto_schedule_readers(lines[start]))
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
        // Blank lines and comment-only lines never terminate a YAML block; indentless sequence
        // entries (`- ...`) at the parent key's indent belong to the key's value.
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let spaces = leading_spaces(line);
        if spaces == indent && (trimmed == "-" || trimmed.starts_with("- ")) {
            continue;
        }
        if spaces <= indent {
            block_end = idx;
            break;
        }
    }
    // Preserve trailing blank lines and trailing comments aligned at or outside `indent` (which
    // belong to the following key/section rather than this block).
    while block_end > block_start + 1 {
        let line = lines[block_end - 1];
        let trimmed = line.trim();
        if trimmed.is_empty() || (trimmed.starts_with('#') && leading_spaces(line) <= indent) {
            block_end -= 1;
        } else {
            break;
        }
    }
    Some((block_start, block_end))
}

struct AgentsJob {
    with_start: usize,
    with_end: usize,
    item_indent: usize,
    sibling_jobs: Vec<String>,
    job_input: Option<String>,
}

fn is_agents_workflow_ref(uses: &str) -> bool {
    let value = unquote_yaml(uses);
    if value == "./.github/workflows/agents.yml" {
        return true;
    }
    let Some((path, reference)) = value.split_once('@') else {
        return false;
    };
    !reference.trim().is_empty()
        && path.eq_ignore_ascii_case("BSteffaniak/bcode/.github/workflows/agents.yml")
}

fn verify_expected_job(agents_job: &AgentsJob, expected_job: Option<&str>) -> Result<(), String> {
    let Some(expected) = expected_job else {
        return Ok(());
    };
    match agents_job.job_input.as_deref() {
        Some(actual) if actual == expected => Ok(()),
        Some(actual) => Err(format!(
            "workflow's agents job runs `{actual}`, not `{expected}`"
        )),
        None => Err(format!(
            "workflow's agents job has no `with.job` matching `{expected}`"
        )),
    }
}

enum ExpectedSchedule<'a> {
    Any,
    Absent,
    Cron(&'a str),
}

/// Validates that the edited workflow parses as valid YAML with an `on:` mapping, a `jobs:`
/// mapping, and the expected `on.schedule` state before anything is written to GitHub.
fn validate_workflow_yaml(yaml: &str, expected: ExpectedSchedule<'_>) -> Result<(), String> {
    let parsed: yaml_serde::Value = yaml_serde::from_str(yaml)
        .map_err(|error| format!("resulting workflow is not valid YAML: {error}"))?;
    let Some(root) = parsed.as_mapping() else {
        return Err("resulting workflow is not a YAML mapping".to_owned());
    };
    let on = root
        .get(yaml_serde::Value::String("on".to_owned()))
        .or_else(|| root.get(yaml_serde::Value::Bool(true)))
        .and_then(yaml_serde::Value::as_mapping)
        .ok_or_else(|| "resulting workflow `on:` section is not a YAML mapping".to_owned())?;
    let schedule = on.get(yaml_serde::Value::String("schedule".to_owned()));
    match (expected, schedule) {
        (ExpectedSchedule::Any, _) | (ExpectedSchedule::Absent, None) => {}
        (ExpectedSchedule::Absent, Some(_)) => {
            return Err("resulting workflow still contains `on.schedule` after removal".to_owned());
        }
        (ExpectedSchedule::Cron(expected_cron), Some(value)) => {
            let entries = value
                .as_sequence()
                .ok_or_else(|| "resulting `on.schedule` is not a sequence".to_owned())?;
            let crons: Vec<&str> = entries
                .iter()
                .filter_map(|item| {
                    item.as_mapping()?
                        .get(yaml_serde::Value::String("cron".to_owned()))?
                        .as_str()
                })
                .collect();
            if crons != [expected_cron] {
                return Err(format!(
                    "resulting `on.schedule` crons {crons:?} did not match `{expected_cron}`"
                ));
            }
        }
        (ExpectedSchedule::Cron(_), None) => {
            return Err("resulting workflow is missing `on.schedule`".to_owned());
        }
    }
    if !root
        .get(yaml_serde::Value::String("jobs".to_owned()))
        .is_some_and(yaml_serde::Value::is_mapping)
    {
        return Err("resulting workflow `jobs:` section is not a YAML mapping".to_owned());
    }
    Ok(())
}

/// Finds the single job under `jobs:` that calls Bcode's reusable `.github/workflows/agents.yml`,
/// recording any sibling job names and its `with.job` value.
fn find_agents_job(lines: &[&str]) -> Result<AgentsJob, String> {
    let Some((section_start, section_end)) = find_top_section(lines, "jobs:") else {
        return Err("workflow has no `jobs:` section".to_owned());
    };
    let Some(job_indent) = first_child_indent(lines, section_start + 1, section_end) else {
        return Err("workflow has no jobs under `jobs:`".to_owned());
    };
    let mut entries = Vec::new();
    for (idx, line) in lines
        .iter()
        .enumerate()
        .take(section_end)
        .skip(section_start + 1)
    {
        let trimmed = line.trim();
        if !trimmed.is_empty() && !trimmed.starts_with('#') && leading_spaces(line) == job_indent {
            let id = trimmed
                .split_once(':')
                .map_or(trimmed, |(name, _)| name.trim())
                .to_owned();
            entries.push((idx, id));
        }
    }
    let mut matches = Vec::new();
    let mut sibling_jobs = Vec::new();
    for (pos, (entry_start, id)) in entries.iter().enumerate() {
        let mut entry_end = entries.get(pos + 1).map_or(section_end, |(idx, _)| *idx);
        while entry_end > entry_start + 1 && lines[entry_end - 1].trim().is_empty() {
            entry_end -= 1;
        }
        let is_agents =
            first_child_indent(lines, entry_start + 1, entry_end).and_then(|prop_indent| {
                let (uses_idx, _) =
                    find_block(lines, entry_start + 1, entry_end, prop_indent, "uses:")?;
                let (_, uses_value) = lines[uses_idx].split_once("uses:")?;
                is_agents_workflow_ref(uses_value).then_some((*entry_start, entry_end, prop_indent))
            });
        if let Some(found) = is_agents {
            matches.push(found);
        } else {
            sibling_jobs.push(id.clone());
        }
    }
    let [(entry_start, entry_end, prop_indent)] = matches.as_slice() else {
        return Err(if matches.is_empty() {
            "workflow has no job calling Bcode's `.github/workflows/agents.yml`".to_owned()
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
    let job_input = find_block(lines, with_start + 1, with_end, item_indent, "job:")
        .and_then(|(idx, _)| lines[idx].split_once("job:"))
        .map(|(_, value)| unquote_yaml(value))
        .filter(|value| !value.is_empty());
    Ok(AgentsJob {
        with_start,
        with_end,
        item_indent,
        sibling_jobs,
        job_input,
    })
}

fn unquote_yaml(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(value) = yaml_serde::from_str::<yaml_serde::Value>(trimmed) {
        match value {
            yaml_serde::Value::String(text) => return text,
            yaml_serde::Value::Number(num) => return num.to_string(),
            _ => {}
        }
    }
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

fn add_workflow(
    root: &Path,
    repository: &str,
    job: &str,
    name: &str,
    gh: &str,
) -> Result<(), String> {
    if is_kept(root, repository, job, gh)? {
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
        gh,
    )?;
    println!("Added .github/workflows/agents-{job}.yml to {repository}.");
    Ok(())
}

fn allow_pull_requests(root: &Path, repository: &str, env: &mut Env<'_>) -> Result<(), String> {
    let path = format!("repos/{repository}/actions/permissions/workflow");
    let allowed = output(
        root,
        env.gh,
        &["api", &path, "--jq", ".can_approve_pull_request_reviews"],
    )?;
    if allowed.trim() == "true" {
        return Ok(());
    }
    let answer = env.ask(&format!(
        "GitHub does not let workflows open pull requests in {repository} yet. Allow it, so that \
         the agents can? The same setting lets workflows approve pull requests. [Y/n] "
    ))?;
    let confirmed = match answer.as_deref() {
        Some(text) if matches!(text.to_ascii_lowercase().as_str(), "y" | "yes") => true,
        Some("") => env.interactive_tty,
        _ => false,
    };
    if !confirmed {
        println!("Runs push a branch then, and link to it.");
        return Ok(());
    }
    output(
        root,
        env.gh,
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
        let added = set_schedule(legacy, Some("rustdoc"), Some("0 6 * * 1")).expect("add");
        assert_eq!(read_schedule(&added).as_deref(), Some("0 6 * * 1"));
        assert!(added.contains("  schedule:\n    - cron: \"0 6 * * 1\"\n  workflow_dispatch:\n"));
        assert!(added.contains("all: ${{ inputs.all == true }}\n"));
        assert!(added.contains("packages: ${{ inputs.packages || '' }}\n"));
        assert!(added.contains("bcode: v1.2.3\n"));
        assert!(added.contains("setup: sudo apt-get install -y libssl-dev\n"));
        assert!(added.contains("github-token: ${{ secrets.CUSTOM_TOKEN }}\n"));

        // Change schedule.
        let changed = set_schedule(&added, Some("rustdoc"), Some("30 4 * * *")).expect("change");
        assert_eq!(read_schedule(&changed).as_deref(), Some("30 4 * * *"));
        assert_eq!(changed.matches("schedule:").count(), 1);

        // Add readers and max-packages.
        let with_readers =
            set_with_input(&changed, Some("rustdoc"), "readers", Some("\"alice,bob\""))
                .expect("readers");
        assert_eq!(read_readers(&with_readers), ["alice", "bob"]);
        let with_limit = set_with_input(&with_readers, Some("rustdoc"), "max-packages", Some("5"))
            .expect("limit");
        assert!(with_limit.contains("      max-packages: 5\n"));

        // Remove schedule: removes only the `schedule:` block.
        let removed = set_schedule(&with_limit, Some("rustdoc"), None).expect("remove");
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
        // GitHub Actions / actionlint weekday bounds (0/SUN through 6/SAT) and 5-minute minimum
        // effective interval (including lists, ranges, steps, and hour/midnight wraparound).
        for good in [
            "rustdoc=0 6 * * 0",
            "rustdoc=0 6 * * SUN",
            "rustdoc=0 6 * * 6",
            "rustdoc=0 6 * * SAT",
            "rustdoc=0 6 * * 0-6",
            "rustdoc=0 6 * * SUN-SAT",
            "rustdoc=0 6 * * 0,3,6",
            "rustdoc=*/5 * * * *",
            "rustdoc=*/6 * * * *",
            "rustdoc=0-59/5 * * * *",
            "rustdoc=1/5 * * * *",
            "rustdoc=0,5,10 * * * *",
            "rustdoc=0,55 * * * *",
            "rustdoc=58,2 6 * * 1",
            "rustdoc=58,2 0,23 * * 1,3",
            "rustdoc=58,2 0,23 1 1 *",
            "rustdoc=0 6 29 2 *",
        ] {
            assert!(parse_schedule_arg(good).is_ok(), "{good}");
        }
        for bad in [
            "readme",
            "review=daily",
            "mention=weekly",
            "../x=daily",
            "readme=* * * *",
            "readme=* * * * * *",
            "readme=* * * * *",
            "readme=*/1 * * * *",
            "readme=*/2 * * * *",
            "readme=*/4 * * * *",
            "readme=*/7 * * * *",
            "readme=0-59/4 * * * *",
            "readme=0,4 * * * *",
            "readme=0-4 6 * * 1",
            "readme=58,2 * * * *",
            "readme=0,56 * * * *",
            "readme=58,2 0,23 * * *",
            "readme=58,2 0,23 * * 0,6",
            "readme=58,2 0,23 31,1 * *",
            "readme=0 6 31 2 *",
            "readme=60 * * * *",
            "readme=* 24 * * *",
            "readme=* * 0 * *",
            "readme=* * * 13 *",
            "readme=0 6 * * 7",
            "readme=0 6 * * 1,7",
            "readme=0 6 * * 0,7",
            "readme=0 6 * * 1-7",
            "readme=0 6 * * 5-7",
            "readme=0 6 * * 7-7",
            "readme=0 6 * * 1-7/2",
            "readme=0 6 * * 7/1",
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
        let repo_a =
            set_with_input(&base, Some("security"), "readers", Some("\"alice\"")).expect("repo a");
        let repo_b =
            set_with_input(&base, Some("security"), "readers", Some("\"bob\"")).expect("repo b");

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

        // Adding a schedule to a workflow with an independent sibling job is rejected so unrelated
        // automation is not silently started on a timer.
        let err = set_schedule(with_setup_job, Some("security"), Some("0 6 * * 1"))
            .expect_err("must reject sibling job on schedule");
        assert!(err.contains("prepare"), "{err}");

        // `set_with_input` still targets ONLY the agents job and never touches `prepare`'s `with:`.
        let with_readers = set_with_input(
            with_setup_job,
            Some("security"),
            "readers",
            Some("\"alice\""),
        )
        .expect("readers");
        let with_limit = set_with_input(&with_readers, Some("security"), "max-packages", Some("5"))
            .expect("max-packages");

        assert_eq!(read_readers(&with_limit), ["alice"]);
        let (before_agents, after_agents) = with_limit
            .split_once("  run-agents:\n")
            .expect("run-agents");
        assert!(before_agents.contains("          readers: \"wrong-reader\"\n"));
        assert!(before_agents.contains("          all: ${{ inputs.all }}\n"));
        assert!(!before_agents.contains("max-packages:"));
        assert!(after_agents.contains("      readers: \"alice\"\n"));
        assert!(after_agents.contains("      max-packages: 5\n"));

        // Mismatched `with.job` is rejected before writing.
        let err = set_schedule(with_setup_job, Some("readme"), None)
            .expect_err("must reject mismatched job");
        assert!(err.contains("security") && err.contains("readme"), "{err}");
        let err = set_with_input(with_setup_job, Some("readme"), "max-packages", Some("4"))
            .expect_err("must reject mismatched job");
        assert!(err.contains("security") && err.contains("readme"), "{err}");
    }

    #[test]
    fn schedule_edits_reject_foreign_ambiguous_and_missing_callers() {
        // Non-Bcode caller repo is rejected even if its path ends with `/.github/workflows/agents.yml`.
        let foreign_caller = "\
name: \"Other\"

on:
  workflow_dispatch:

jobs:
  agents:
    uses: other-org/other-repo/.github/workflows/agents.yml@main
    with:
      job: readme
";
        assert!(set_schedule(foreign_caller, Some("readme"), Some("0 6 * * 1")).is_err());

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
        let err = set_schedule(ambiguous, Some("readme"), Some("0 6 * * 1"))
            .expect_err("ambiguous schedule");
        assert!(err.contains("multiple jobs"), "{err}");
        let err = set_with_input(ambiguous, Some("readme"), "max-packages", Some("4"))
            .expect_err("ambiguous with");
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
        assert!(set_with_input(no_agents, Some("readme"), "readers", Some("\"alice\"")).is_err());
    }

    #[test]
    fn schedule_removal_and_replacement_handle_aligned_comments_and_indentless_sequences() {
        let triggers = |yaml: &str| -> Vec<String> {
            let parsed: yaml_serde::Value = yaml_serde::from_str(yaml).expect("valid yaml");
            let root = parsed.as_mapping().expect("root mapping");
            let on = root
                .get(yaml_serde::Value::String("on".to_owned()))
                .or_else(|| root.get(yaml_serde::Value::Bool(true)))
                .and_then(yaml_serde::Value::as_mapping)
                .expect("on mapping");
            on.keys()
                .filter_map(|key| key.as_str().map(str::to_owned))
                .collect()
        };

        // Case 1: Same-indent comment between `schedule:` and its indented cron list, plus a
        // same-indent comment belonging to `workflow_dispatch:`.
        let with_aligned_comment = "\
name: \"README accuracy\"

on:
  schedule:
  # Weekly Monday run
    - cron: \"0 6 * * 1\"
  # Keep manual dispatch
  workflow_dispatch:

jobs:
  agents:
    uses: BSteffaniak/bcode/.github/workflows/agents.yml@master
    with:
      job: readme
";
        let removed = set_schedule(with_aligned_comment, Some("readme"), None).expect("remove");
        assert_eq!(triggers(&removed), ["workflow_dispatch"]);
        assert!(removed.contains("  # Keep manual dispatch\n"), "{removed}");
        assert!(!removed.contains("0 6 * * 1"), "{removed}");

        let replaced =
            set_schedule(with_aligned_comment, Some("readme"), Some("0 8 * * 2")).expect("replace");
        assert_eq!(read_schedule(&replaced).as_deref(), Some("0 8 * * 2"));
        assert!(!replaced.contains("0 6 * * 1"), "{replaced}");
        assert_eq!(triggers(&replaced), ["schedule", "workflow_dispatch"]);

        // Case 2: Valid YAML indentless sequence under `schedule:`.
        let with_indentless_seq = "\
name: \"README accuracy\"

on:
  schedule:
  - cron: \"0 6 * * 1\"
  - cron: \"0 18 * * 5\"
  workflow_dispatch:

jobs:
  agents:
    uses: ./.github/workflows/agents.yml
    with:
      job: readme
";
        let removed = set_schedule(with_indentless_seq, Some("readme"), None).expect("remove");
        assert_eq!(triggers(&removed), ["workflow_dispatch"]);
        assert!(!removed.contains("cron:"), "{removed}");

        let replaced =
            set_schedule(with_indentless_seq, Some("readme"), Some("0 9 * * 3")).expect("replace");
        assert_eq!(read_schedule(&replaced).as_deref(), Some("0 9 * * 3"));
        assert_eq!(replaced.matches("cron:").count(), 1, "{replaced}");

        // Case 3: Inline `on:` form is rejected before writing.
        let inline_on = "\
name: \"README accuracy\"
on: [workflow_dispatch]
jobs:
  agents:
    uses: ./.github/workflows/agents.yml
    with:
      job: readme
";
        assert!(set_schedule(inline_on, Some("readme"), Some("0 6 * * 1")).is_err());
    }

    #[test]
    fn scheduled_caller_emits_max_packages_so_legacy_reusable_workflows_fail_closed() {
        use std::collections::BTreeSet;

        let pinned_legacy = "\
name: \"Rustdoc accuracy\"

on:
  workflow_dispatch:
    inputs:
      packages:
        type: string
      all:
        type: boolean

jobs:
  agents:
    uses: BSteffaniak/bcode/.github/workflows/agents.yml@529335ba3617a40be3aad6d6ec48a94adca45757
    with:
      job: rustdoc
      bcode: 529335ba3617a40be3aad6d6ec48a94adca45757
      packages: ${{ inputs.packages }}
      all: ${{ inputs.all }}
";
        let updates = plan_schedule_updates(
            &[(
                "org/repo".to_owned(),
                pinned_legacy.to_owned(),
                Some("sha1".into()),
            )],
            "rustdoc",
            false,
            Some("0 6 * * 1"),
            &[],
            None,
        )
        .expect("plan schedule");
        let parsed: yaml_serde::Value =
            yaml_serde::from_str(&updates[0].updated).expect("valid caller yaml");
        let with = parsed["jobs"]["agents"]["with"]
            .as_mapping()
            .expect("agents with mapping");
        assert_eq!(
            with.get(yaml_serde::Value::String("max-packages".to_owned()))
                .and_then(yaml_serde::Value::as_u64),
            Some(0),
            "scheduled callers must explicitly emit `max-packages: 0` when absent"
        );
        let emitted_keys: BTreeSet<&str> =
            with.keys().filter_map(yaml_serde::Value::as_str).collect();

        // Pre-schedule reusable `agents.yml` (at 529335ba3617...) did not declare `max-packages`,
        // so GitHub Actions rejects this caller before running the legacy manual Plan step.
        let legacy_inputs: BTreeSet<&str> = [
            "job",
            "packages",
            "all",
            "guidance",
            "model",
            "runners",
            "per-runner",
            "at-once",
            "bcode",
            "setup",
        ]
        .into_iter()
        .collect();
        assert!(
            emitted_keys.iter().any(|key| !legacy_inputs.contains(key)),
            "scheduled caller must require an input absent from legacy reusable workflows"
        );

        // Current reusable `.github/workflows/agents.yml` declares every emitted input.
        let current_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.github/workflows/agents.yml");
        let current_yaml = std::fs::read_to_string(&current_path).expect("read agents.yml");
        let current: yaml_serde::Value =
            yaml_serde::from_str(&current_yaml).expect("valid agents.yml");
        let on = current
            .as_mapping()
            .and_then(|map| {
                map.get(yaml_serde::Value::String("on".to_owned()))
                    .or_else(|| map.get(yaml_serde::Value::Bool(true)))
            })
            .expect("on");
        let current_inputs: BTreeSet<&str> = on["workflow_call"]["inputs"]
            .as_mapping()
            .expect("workflow_call.inputs")
            .keys()
            .filter_map(yaml_serde::Value::as_str)
            .collect();
        for key in &emitted_keys {
            assert!(
                current_inputs.contains(key),
                "current agents.yml is missing emitted input `{key}`"
            );
        }
    }

    #[test]
    fn disabling_schedule_removes_auto_guard_and_preserves_user_max_packages() {
        use std::collections::BTreeSet;

        let pinned_legacy = "\
name: \"Rustdoc accuracy\"

on:
  workflow_dispatch:
    inputs:
      packages:
        type: string
      all:
        type: boolean

jobs:
  agents:
    uses: BSteffaniak/bcode/.github/workflows/agents.yml@529335ba3617a40be3aad6d6ec48a94adca45757
    with:
      job: rustdoc
      bcode: 529335ba3617a40be3aad6d6ec48a94adca45757
      packages: ${{ inputs.packages }}
      all: ${{ inputs.all }}
";
        let legacy_inputs: BTreeSet<&str> = [
            "job",
            "packages",
            "all",
            "guidance",
            "model",
            "runners",
            "per-runner",
            "at-once",
            "bcode",
            "setup",
        ]
        .into_iter()
        .collect();

        // Enable then disable: the auto-inserted `max-packages: 0` guard is removed so the
        // legacy caller returns to only inputs accepted by the pre-schedule reusable workflow.
        let enabled =
            set_schedule(pinned_legacy, Some("rustdoc"), Some("0 6 * * 1")).expect("enable");
        let disabled = set_schedule(&enabled, Some("rustdoc"), None).expect("disable");
        let disabled_parsed: yaml_serde::Value =
            yaml_serde::from_str(&disabled).expect("valid disabled yaml");
        let disabled_keys: BTreeSet<&str> = disabled_parsed["jobs"]["agents"]["with"]
            .as_mapping()
            .expect("disabled with")
            .keys()
            .filter_map(yaml_serde::Value::as_str)
            .collect();
        assert!(
            disabled_keys.iter().all(|key| legacy_inputs.contains(key)),
            "disabling schedule left non-legacy input(s): {disabled_keys:?}"
        );
        assert_eq!(read_schedule(&disabled), None);

        // User-configured `max-packages` (including explicit `0` or custom values) is preserved
        // across schedule updates and removal.
        for limit in ["4", "0"] {
            let custom = set_with_input(&enabled, Some("rustdoc"), "max-packages", Some(limit))
                .expect("custom limit");
            let rescheduled =
                set_schedule(&custom, Some("rustdoc"), Some("0 8 * * 2")).expect("edit");
            let turned_off = set_schedule(&rescheduled, Some("rustdoc"), None).expect("off");
            assert!(
                turned_off.contains(&format!("max-packages: {limit}\n")),
                "{turned_off}"
            );
        }
    }

    #[test]
    fn confidential_legacy_roundtrip_reverts_added_readers_and_preserves_preexisting_policy() {
        use std::collections::BTreeSet;

        let legacy_security = "\
name: \"Security fixes\"

on:
  workflow_dispatch:
    inputs:
      packages:
        type: string
      all:
        type: boolean

jobs:
  agents:
    uses: BSteffaniak/bcode/.github/workflows/agents.yml@529335ba3617a40be3aad6d6ec48a94adca45757
    with:
      job: security
      bcode: 529335ba3617a40be3aad6d6ec48a94adca45757
      packages: ${{ inputs.packages }}
      all: ${{ inputs.all }}
";
        let legacy_inputs: BTreeSet<&str> = [
            "job",
            "packages",
            "all",
            "guidance",
            "model",
            "runners",
            "per-runner",
            "at-once",
            "bcode",
            "setup",
        ]
        .into_iter()
        .collect();
        let update = |yaml: &str, cron: Option<&str>, readers: &[&str]| {
            let owned: Vec<String> = readers.iter().map(|&r| r.to_owned()).collect();
            plan_schedule_updates(
                &[("org/repo".to_owned(), yaml.to_owned(), Some("sha".into()))],
                "security",
                true,
                cron,
                &owned,
                None,
            )
            .expect("plan security update")
            .pop()
            .expect("one update")
            .updated
        };

        // 1. Enable, reschedule, and disable on a legacy pin without pre-existing `readers:`:
        //    reverts BOTH the auto-inserted `max-packages` guard AND schedule-added `readers`.
        let enabled = update(legacy_security, Some("0 6 * * 1"), &["alice"]);
        assert_eq!(read_readers(&enabled), ["alice"]);
        assert_eq!(read_schedule(&enabled).as_deref(), Some("0 6 * * 1"));

        let resched = update(&enabled, Some("0 6 * * *"), &["alice", "bob"]);
        assert_eq!(read_readers(&resched), ["alice", "bob"]);

        let disabled = update(&resched, None, &[]);
        let parsed: yaml_serde::Value = yaml_serde::from_str(&disabled).expect("valid yaml");
        let remaining_keys: BTreeSet<&str> = parsed["jobs"]["agents"]["with"]
            .as_mapping()
            .expect("with")
            .keys()
            .filter_map(yaml_serde::Value::as_str)
            .collect();
        assert!(
            remaining_keys.iter().all(|key| legacy_inputs.contains(key)),
            "disabling left non-legacy input(s): {remaining_keys:?}"
        );
        assert_eq!(read_schedule(&disabled), None);
        assert_eq!(read_readers(&disabled), Vec::<String>::new());

        // 2. Pre-existing `readers` policy before scheduling is preserved across enable + off.
        let with_policy = set_with_input(
            legacy_security,
            Some("security"),
            "readers",
            Some("\"alice\""),
        )
        .expect("preexisting policy");
        let policy_on = update(&with_policy, Some("0 6 * * 1"), &[]);
        let policy_off = update(&policy_on, None, &[]);
        assert_eq!(read_readers(&policy_off), ["alice"]);
        assert_eq!(read_schedule(&policy_off), None);
    }

    #[cfg(unix)]
    fn write_test_executable(path: &Path, content: &str) {
        // Write and chmod inside a short-lived child process so the test binary never holds an
        // `O_WRONLY` descriptor to the script inode across a concurrent sibling `fork()` (which
        // otherwise causes intermittent Linux `ETXTBSY` errors under parallel `cargo test`).
        let dir = path.parent().expect("script parent");
        let path_str = path.to_str().expect("utf8 script path");
        run(
            dir,
            "sh",
            &["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh", path_str],
            Some(content),
        )
        .expect("write executable test script");
    }

    #[cfg(unix)]
    #[test]
    fn current_reusable_workflow_plan_step_rejects_legacy_binary_on_schedule_but_runs_manual() {
        let current_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.github/workflows/agents.yml");
        let current_yaml = std::fs::read_to_string(&current_path).expect("read agents.yml");
        let current: yaml_serde::Value =
            yaml_serde::from_str(&current_yaml).expect("valid agents.yml");
        let plan_script = current["jobs"]["plan"]["steps"]
            .as_sequence()
            .expect("plan steps")
            .iter()
            .find(|step| step["id"].as_str() == Some("plan"))
            .and_then(|step| step["run"].as_str())
            .expect("plan run script");

        let dir = tempfile::tempdir().expect("dir");
        let args_log = dir.path().join("plan-args.log");
        let stub = dir.path().join("bcode");
        write_test_executable(
            &stub,
            &format!(
                "#!/usr/bin/env bash\n\
                 if [[ \"$*\" == *\"--help\"* ]]; then\n\
                   echo \"Usage: bcode github-agents plan [OPTIONS] <JOB>\"\n\
                   echo \"  --runners <RUNNERS>\"\n\
                   echo \"  --per-runner <PER_RUNNER>\"\n\
                   echo \"  --parts <PARTS>\"\n\
                   echo \"  --all\"\n\
                   exit 0\n\
                 fi\n\
                 printf '%s\\n' \"$*\" >> \"{}\"\n",
                args_log.display()
            ),
        );

        let path_env = format!(
            "{}:{}",
            dir.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let run_step = |scheduled: &str| {
            std::process::Command::new("bash")
                .args(["-euo", "pipefail", "-c", plan_script])
                .env("PATH", &path_env)
                .env("JOB", "rustdoc")
                .env("PACKAGES", "")
                .env("ALL", "false")
                .env("RUNNERS", "10")
                .env("PER_RUNNER", "8")
                .env("MAX_PACKAGES", "0")
                .env("SCHEDULED", scheduled)
                .env("PRIVATE", "false")
                .env("READERS", "")
                .env("ACTOR", "alice")
                .output()
                .expect("run plan step")
        };

        // Scheduled run against an older binary fails closed and never invokes legacy `plan`.
        let scheduled_out = run_step("true");
        assert!(!scheduled_out.status.success(), "scheduled must fail");
        let stdout = String::from_utf8_lossy(&scheduled_out.stdout);
        assert!(
            stdout.contains("does not support scheduled runs"),
            "{stdout}"
        );
        assert!(!args_log.exists(), "legacy plan must not run on schedule");

        // Manual run without new inputs still invokes the legacy binary cleanly.
        let manual_out = run_step("false");
        assert!(
            manual_out.status.success(),
            "manual failed: {}",
            String::from_utf8_lossy(&manual_out.stderr)
        );
        let logged = std::fs::read_to_string(&args_log).expect("read log");
        assert!(
            logged.contains("github-agents plan rustdoc --runners 10"),
            "{logged}"
        );
        assert!(!logged.contains("--scheduled"), "{logged}");
    }

    #[cfg(unix)]
    fn make_fake_gh(dir: &Path, existing_yaml: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let log_path = dir.join("gh.log");
        let encoded = run(dir, "base64", &[], Some(existing_yaml))
            .expect("base64")
            .replace('\n', "");
        let existing_json = serde_json::json!({ "content": encoded, "sha": "sha-existing" });
        let gh_path = dir.join("fake-gh");
        let script = format!(
            "#!/usr/bin/env bash\n\
             printf '%s\\n' \"$*\" >> \"{}\"\n\
             if [[ \"$*\" == *\"--method PUT\"* ]]; then\n\
               exit 0\n\
             fi\n\
             if [[ \"$*\" == *\"actions/permissions/workflow\"* ]]; then\n\
               echo \"false\"\n\
               exit 0\n\
             fi\n\
             if [[ \"$*\" == *\"org/has-schedule/contents/.github/workflows/agents-readme.yml\"* ]]; then\n\
               printf '%s\\n' '{}'\n\
               exit 0\n\
             fi\n\
             echo \"gh: Not Found (HTTP 404)\" >&2\n\
             exit 1\n",
            log_path.display(),
            existing_json
        );
        write_test_executable(&gh_path, &script);
        (gh_path, log_path)
    }

    #[cfg(unix)]
    #[test]
    fn schedule_removal_skips_permissions_and_missing_callers_and_eof_fails_closed() {
        let dir = tempfile::tempdir().expect("dir");
        let base = workflow(dir.path(), "readme", "/bcode").expect("workflow");
        let scheduled = set_schedule(&base, Some("readme"), Some("0 6 * * 1")).expect("sched");
        let (gh_path, log_path) = make_fake_gh(dir.path(), &scheduled);
        let gh = gh_path.to_str().expect("utf8 path");

        // 1. Bulk removal across one scheduled caller and one absent caller with EOF stdin:
        //    only the existing caller gets a workflow PUT, and permissions are never touched.
        let mut eof = std::io::Cursor::new(Vec::<u8>::new());
        let mut env = Env {
            gh,
            input: &mut eof,
            interactive_tty: false,
        };
        init_with(
            dir.path(),
            vec!["org/has-schedule".to_owned(), "org/missing".to_owned()],
            &[],
            "/bcode",
            &Changes {
                sign_in: Vec::new(),
                sign_out: Vec::new(),
                schedules: vec![("readme".to_owned(), None)],
                readers: Vec::new(),
                max_packages: None,
            },
            &mut env,
        )
        .expect("bulk remove");
        let log = std::fs::read_to_string(&log_path).expect("read log");
        let puts: Vec<&str> = log
            .lines()
            .filter(|line| line.contains("--method PUT"))
            .collect();
        assert_eq!(puts.len(), 1, "expected exactly 1 PUT, got: {puts:?}");
        assert!(
            puts[0].contains("org/has-schedule/contents/.github/workflows/agents-readme.yml"),
            "{}",
            puts[0]
        );
        assert!(
            !log.contains("actions/permissions/workflow"),
            "removal-only init must not touch workflow permissions: {log}"
        );

        // 2. Enabling a schedule with disabled permissions and EOF (or non-TTY blank line)
        //    fails closed and never sends a permissions PUT.
        for raw_input in [&b""[..], &b"\n"[..]] {
            std::fs::write(&log_path, "").expect("clear log");
            let mut input = std::io::Cursor::new(raw_input.to_vec());
            let mut env = Env {
                gh,
                input: &mut input,
                interactive_tty: false,
            };
            init_with(
                dir.path(),
                vec!["org/has-schedule".to_owned()],
                &[],
                "/bcode",
                &Changes {
                    sign_in: Vec::new(),
                    sign_out: Vec::new(),
                    schedules: vec![("readme".to_owned(), Some("0 6 * * 1".to_owned()))],
                    readers: Vec::new(),
                    max_packages: None,
                },
                &mut env,
            )
            .expect("enable with closed/non-tty input");
            let log = std::fs::read_to_string(&log_path).expect("read log");
            assert!(
                !log.lines().any(|line| {
                    line.contains("actions/permissions/workflow") && line.contains("--method PUT")
                }),
                "EOF / non-TTY empty input must not grant workflow permissions: {log}"
            );
        }

        // 3. Explicit affirmative `"y\n"` grants workflow permissions as consented.
        std::fs::write(&log_path, "").expect("clear log");
        let mut yes = std::io::Cursor::new(b"y\n".to_vec());
        let mut env = Env {
            gh,
            input: &mut yes,
            interactive_tty: false,
        };
        allow_pull_requests(dir.path(), "org/has-schedule", &mut env).expect("allow with y");
        let log = std::fs::read_to_string(&log_path).expect("read log");
        assert!(
            log.lines().any(|line| {
                line.contains("actions/permissions/workflow") && line.contains("--method PUT")
            }),
            "explicit yes should enable workflow permissions: {log}"
        );
    }

    #[cfg(unix)]
    fn make_fake_gh_mixed(dir: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let legacy_readme = "\
name: \"README accuracy\"

on:
  schedule:
    - cron: \"0 6 * * 1\"
  workflow_dispatch:
    inputs:
      packages:
        type: string
      all:
        type: boolean

jobs:
  agents:
    uses: BSteffaniak/bcode/.github/workflows/agents.yml@529335ba3617a40be3aad6d6ec48a94adca45757
    with:
      job: readme
      bcode: 529335ba3617a40be3aad6d6ec48a94adca45757
      max-packages: 0 # requires schedule-capable agents.yml
      packages: ${{ inputs.packages || '' }}
      all: ${{ inputs.all == true }}
";
        let security_with_policy = "\
name: \"Security fixes\"

on:
  schedule:
    - cron: \"0 6 * * 1\"
  workflow_dispatch:

jobs:
  agents:
    uses: BSteffaniak/bcode/.github/workflows/agents.yml@master
    with:
      job: security
      bcode: master
      readers: \"alice\"
      max-packages: 0 # requires schedule-capable agents.yml
";
        let out_dir = dir.join("puts");
        std::fs::create_dir_all(&out_dir).expect("puts dir");
        let encode = |text: &str| {
            let b64 = run(dir, "base64", &[], Some(text))
                .expect("base64")
                .replace('\n', "");
            serde_json::json!({ "content": b64, "sha": "sha-1" }).to_string()
        };
        let gh_path = dir.join("fake-gh-mixed");
        let script = format!(
            "#!/usr/bin/env bash\n\
             if [[ \"$*\" == *\"--method PUT\"* ]]; then\n\
               target=\"$2\"\n\
               name=\"$(basename \"$target\")\"\n\
               for arg in \"$@\"; do\n\
                 if [[ \"$arg\" == content=* ]]; then\n\
                   printf '%s' \"${{arg#content=}}\" | base64 --decode > \"{}/$name\"\n\
                 fi\n\
               done\n\
               exit 0\n\
             fi\n\
             if [[ \"$*\" == *\"actions/permissions/workflow\"* ]]; then\n\
               echo \"true\"\n\
               exit 0\n\
             fi\n\
             if [[ \"$*\" == *\"agents-readme.yml\"* ]]; then\n\
               printf '%s\\n' '{}'\n\
               exit 0\n\
             fi\n\
             if [[ \"$*\" == *\"agents-security.yml\"* ]]; then\n\
               printf '%s\\n' '{}'\n\
               exit 0\n\
             fi\n\
             echo \"gh: Not Found (HTTP 404)\" >&2\n\
             exit 1\n",
            out_dir.display(),
            encode(legacy_readme),
            encode(security_with_policy),
        );
        write_test_executable(&gh_path, &script);
        (gh_path, out_dir)
    }

    #[cfg(unix)]
    #[test]
    fn mixed_schedule_changes_scope_overrides_to_enabled_jobs_and_preserve_disabled_callers() {
        use std::collections::BTreeSet;

        let dir = tempfile::tempdir().expect("dir");
        let agents_dir = dir.path().join(".github/agents");
        std::fs::create_dir_all(&agents_dir).expect("agents dir");
        std::fs::write(agents_dir.join("audit.toml"), "extends = \"security\"\n")
            .expect("audit job");
        let (gh_path, out_dir) = make_fake_gh_mixed(dir.path());
        let gh = gh_path.to_str().expect("utf8");

        let run_init = |schedules: Vec<(&str, Option<&str>)>,
                        readers: Vec<&str>,
                        max_packages: Option<usize>| {
            let mut eof = std::io::Cursor::new(Vec::<u8>::new());
            let mut env = Env {
                gh,
                input: &mut eof,
                interactive_tty: false,
            };
            init_with(
                dir.path(),
                vec!["org/repo".to_owned()],
                &[],
                "/bcode",
                &Changes {
                    sign_in: Vec::new(),
                    sign_out: Vec::new(),
                    schedules: schedules
                        .into_iter()
                        .map(|(j, c)| (j.to_owned(), c.map(str::to_owned)))
                        .collect(),
                    readers: readers.into_iter().map(str::to_owned).collect(),
                    max_packages,
                },
                &mut env,
            )
        };

        // 1. Ambiguous/unsupported override combinations fail before writing anything.
        assert!(run_init(vec![("readme", None)], vec!["alice"], None).is_err());
        assert!(run_init(vec![("readme", None)], vec![], Some(4)).is_err());
        assert!(run_init(vec![("readme", Some("0 6 * * 1"))], vec!["alice"], None).is_err());
        assert_eq!(std::fs::read_dir(&out_dir).expect("dir").count(), 0);

        // 2. Mixed `--schedule readme=off --schedule security=off --schedule audit=weekly
        //    --readers bob --max-packages 4`.
        run_init(
            vec![
                ("readme", None),
                ("security", None),
                ("audit", Some("0 6 * * 1")),
            ],
            vec!["bob"],
            Some(4),
        )
        .expect("mixed schedule update");

        let legacy_inputs: BTreeSet<&str> = [
            "job",
            "packages",
            "all",
            "guidance",
            "model",
            "runners",
            "per-runner",
            "at-once",
            "bcode",
            "setup",
        ]
        .into_iter()
        .collect();
        let readme_out = std::fs::read_to_string(out_dir.join("agents-readme.yml")).expect("rm");
        let parsed_readme: yaml_serde::Value = yaml_serde::from_str(&readme_out).expect("yaml");
        let readme_keys: BTreeSet<&str> = parsed_readme["jobs"]["agents"]["with"]
            .as_mapping()
            .expect("with")
            .keys()
            .filter_map(yaml_serde::Value::as_str)
            .collect();
        assert_eq!(read_schedule(&readme_out), None);
        assert!(
            readme_keys.iter().all(|key| legacy_inputs.contains(key)),
            "disabled legacy readme gained non-legacy inputs: {readme_keys:?}"
        );

        let security_out =
            std::fs::read_to_string(out_dir.join("agents-security.yml")).expect("sec");
        assert_eq!(read_schedule(&security_out), None);
        assert_eq!(read_readers(&security_out), ["alice"]);
        assert!(!security_out.contains("max-packages:"));

        let audit_out = std::fs::read_to_string(out_dir.join("agents-audit.yml")).expect("audit");
        assert_eq!(read_schedule(&audit_out).as_deref(), Some("0 6 * * 1"));
        assert_eq!(read_readers(&audit_out), ["bob"]);
        assert!(audit_out.contains("max-packages: 4\n"), "{audit_out}");
    }

    #[cfg(unix)]
    #[test]
    fn multi_job_schedule_validation_fails_before_any_workflow_write() {
        let dir = tempfile::tempdir().expect("dir");
        let log_path = dir.path().join("gh.log");
        let encode = |text: &str| {
            let b64 = run(dir.path(), "base64", &[], Some(text))
                .expect("base64")
                .replace('\n', "");
            serde_json::json!({ "content": b64, "sha": "sha-1" }).to_string()
        };
        let manual_readme = workflow(dir.path(), "readme", "/bcode").expect("readme");
        let manual_security = workflow(dir.path(), "security", "/bcode").expect("security");
        let gh_path = dir.path().join("fake-gh-atomic");
        let script = format!(
            "#!/usr/bin/env bash\n\
             printf '%s\\n' \"$*\" >> \"{}\"\n\
             if [[ \"$*\" == *\"--method PUT\"* ]]; then exit 0; fi\n\
             if [[ \"$*\" == *\"agents-readme.yml\"* ]]; then printf '%s\\n' '{}'; exit 0; fi\n\
             if [[ \"$*\" == *\"agents-security.yml\"* ]]; then printf '%s\\n' '{}'; exit 0; fi\n\
             echo \"gh: Not Found (HTTP 404)\" >&2; exit 1\n",
            log_path.display(),
            encode(&manual_readme),
            encode(&manual_security),
        );
        write_test_executable(&gh_path, &script);

        let run_case = |jobs: &[&str], schedules: Vec<(&str, Option<&str>)>| {
            std::fs::write(&log_path, "").expect("clear log");
            let mut eof = std::io::Cursor::new(Vec::<u8>::new());
            let mut env = Env {
                gh: gh_path.to_str().expect("utf8"),
                input: &mut eof,
                interactive_tty: false,
            };
            let jobs: Vec<String> = jobs.iter().map(|&j| j.to_owned()).collect();
            let result = init_with(
                dir.path(),
                vec!["org/repo".to_owned()],
                &jobs,
                "/bcode",
                &Changes {
                    sign_in: Vec::new(),
                    sign_out: Vec::new(),
                    schedules: schedules
                        .into_iter()
                        .map(|(j, c)| (j.to_owned(), c.map(str::to_owned)))
                        .collect(),
                    readers: Vec::new(),
                    max_packages: None,
                },
                &mut env,
            );
            let log = std::fs::read_to_string(&log_path).expect("read log");
            (result, log)
        };

        // 1. Multi-job `--schedule` fails before writing any workflow.
        let (result, log) = run_case(
            &[],
            vec![
                ("readme", Some("0 6 * * 1")),
                ("security", Some("0 6 * * 1")),
            ],
        );
        let err = result.expect_err("second job missing readers must fail whole command");
        assert!(
            err.contains("security") && err.contains("--readers"),
            "{err}"
        );
        assert!(
            !log.contains("--method PUT"),
            "failed multi-job schedule command must issue zero PUTs: {log}"
        );

        // 2. Explicit `--jobs review` combined with failing `--schedule security=weekly` fails
        //    before creating the missing `agents-review.yml` workflow.
        let (result, log) = run_case(&["review"], vec![("security", Some("0 6 * * 1"))]);
        let err = result.expect_err("security missing readers must block explicit --jobs review");
        assert!(
            err.contains("security") && err.contains("--readers"),
            "{err}"
        );
        assert!(
            !log.contains("--method PUT"),
            "failed `--jobs review --schedule security=weekly` must issue zero PUTs: {log}"
        );

        // 3. Explicit `--jobs review --jobs nonexistent` fails before creating `agents-review.yml`.
        let (result, log) = run_case(&["review", "nonexistent"], Vec::new());
        assert!(result.is_err(), "unknown second explicit job must fail");
        assert!(
            !log.contains("--method PUT"),
            "failed explicit `--jobs` batch must issue zero PUTs: {log}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn removed_custom_job_can_be_unscheduled_without_local_definition() {
        let dir = tempfile::tempdir().expect("dir");
        // Intentionally NO `.github/agents/audit.toml` in `dir`.
        let out_dir = dir.path().join("puts");
        std::fs::create_dir_all(&out_dir).expect("puts dir");
        let scheduled_audit = "\
name: \"Custom audit\"

on:
  schedule:
    - cron: \"0 6 * * 1\"
  workflow_dispatch:

jobs:
  agents:
    uses: BSteffaniak/bcode/.github/workflows/agents.yml@master
    with:
      job: audit
      bcode: master
      readers: \"alice\" # added for schedule
      max-packages: 0 # requires schedule-capable agents.yml
";
        let b64 = run(dir.path(), "base64", &[], Some(scheduled_audit))
            .expect("base64")
            .replace('\n', "");
        let audit_json = serde_json::json!({ "content": b64, "sha": "sha-audit" }).to_string();
        let gh_path = dir.path().join("fake-gh-deleted-job");
        let script = format!(
            "#!/usr/bin/env bash\n\
             if [[ \"$*\" == *\"--method PUT\"* ]]; then\n\
               target=\"$2\"\n\
               key=\"$(printf '%s' \"$target\" | tr '/' '_')\"\n\
               for arg in \"$@\"; do\n\
                 if [[ \"$arg\" == content=* ]]; then\n\
                   printf '%s' \"${{arg#content=}}\" | base64 --decode > \"{}/$key\"\n\
                 fi\n\
               done\n\
               exit 0\n\
             fi\n\
             if [[ \"$*\" == *\"org/has-audit/contents/.github/workflows/agents-audit.yml\"* ]]; then\n\
               printf '%s\\n' '{}'\n\
               exit 0\n\
             fi\n\
             echo \"gh: Not Found (HTTP 404)\" >&2; exit 1\n",
            out_dir.display(),
            audit_json,
        );
        write_test_executable(&gh_path, &script);
        let gh = gh_path.to_str().expect("utf8");

        let run_audit = |repos: Vec<&str>, cron: Option<&str>| {
            let mut eof = std::io::Cursor::new(Vec::<u8>::new());
            let mut env = Env {
                gh,
                input: &mut eof,
                interactive_tty: false,
            };
            init_with(
                dir.path(),
                repos.into_iter().map(str::to_owned).collect(),
                &[],
                "/bcode",
                &Changes {
                    sign_in: Vec::new(),
                    sign_out: Vec::new(),
                    schedules: vec![("audit".to_owned(), cron.map(str::to_owned))],
                    readers: Vec::new(),
                    max_packages: None,
                },
                &mut env,
            )
        };

        // 1. Enabling a deleted/missing custom job still fails cleanly.
        assert!(run_audit(vec!["org/has-audit"], Some("0 6 * * 1")).is_err());

        // 2. Removing (`off`) works without `.github/agents/audit.toml` for the existing caller
        //    and remains a no-op for the repository lacking the caller.
        run_audit(vec!["org/has-audit", "org/missing-audit"], None)
            .expect("unschedule removed custom job");

        let written: Vec<_> = std::fs::read_dir(&out_dir)
            .expect("puts dir")
            .map(|entry| entry.expect("entry").path())
            .collect();
        assert_eq!(written.len(), 1, "only org/has-audit should be written");
        let content = std::fs::read_to_string(&written[0]).expect("read written");
        assert_eq!(read_schedule(&content), None);
        assert_eq!(read_readers(&content), Vec::<String>::new());
        assert!(!content.contains("max-packages:"));
    }

    #[cfg(unix)]
    fn make_stateful_fake_gh(
        dir: &Path,
        initial: &[(&str, &str)],
    ) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let store = dir.join("store");
        let counts = dir.join("counts");
        std::fs::create_dir_all(&store).expect("store");
        std::fs::create_dir_all(&counts).expect("counts");
        for (file, content) in initial {
            std::fs::write(store.join(format!("{file}.yml")), content).expect("seed yaml");
            std::fs::write(store.join(format!("{file}.sha")), "sha-1").expect("seed sha");
        }
        let gh_path = dir.join("fake-gh-stateful");
        // Stateful fake simulating GitHub Contents API: case-insensitive repo key, strict SHA
        // matching (409 on stale SHA, 422 on missing SHA for existing file), and per-path write
        // counting.
        let script = format!(
            "#!/usr/bin/env bash\n\
             set -euo pipefail\n\
             store=\"{}\"\n\
             counts=\"{}\"\n\
             if [[ \"$*\" == *\"actions/permissions/workflow\"* ]]; then\n\
               echo \"true\"\n\
               exit 0\n\
             fi\n\
             target=\"$2\"\n\
             lower=\"$(printf '%s' \"$target\" | tr '[:upper:]' '[:lower:]')\"\n\
             key=\"$(printf '%s' \"$lower\" | tr '/' '_')\"\n\
             if [[ \"$*\" == *\"--method PUT\"* ]]; then\n\
               req_sha=\"\"\n\
               req_content=\"\"\n\
               for arg in \"$@\"; do\n\
                 if [[ \"$arg\" == sha=* ]]; then req_sha=\"${{arg#sha=}}\"; fi\n\
                 if [[ \"$arg\" == content=* ]]; then req_content=\"${{arg#content=}}\"; fi\n\
               done\n\
               if [[ -f \"$store/$key.sha\" ]]; then\n\
                 cur_sha=\"$(cat \"$store/$key.sha\")\"\n\
                 if [[ -z \"$req_sha\" ]]; then echo \"HTTP 422 missing sha\" >&2; exit 1; fi\n\
                 if [[ \"$req_sha\" != \"$cur_sha\" ]]; then echo \"HTTP 409 stale sha\" >&2; exit 1; fi\n\
                 next_num=$(( ${{cur_sha#sha-}} + 1 ))\n\
                 printf 'sha-%s' \"$next_num\" > \"$store/$key.sha\"\n\
               else\n\
                 printf 'sha-1' > \"$store/$key.sha\"\n\
               fi\n\
               printf '%s' \"$req_content\" | base64 --decode > \"$store/$key.yml\"\n\
               cur_count=0\n\
               if [[ -f \"$counts/$key\" ]]; then cur_count=\"$(cat \"$counts/$key\")\"; fi\n\
               printf '%s' \"$(( cur_count + 1 ))\" > \"$counts/$key\"\n\
               exit 0\n\
             fi\n\
             if [[ -f \"$store/$key.yml\" ]]; then\n\
               b64=\"$(base64 < \"$store/$key.yml\" | tr -d '\\n')\"\n\
               sha=\"$(cat \"$store/$key.sha\")\"\n\
               printf '{{\"content\":\"%s\",\"sha\":\"%s\"}}\\n' \"$b64\" \"$sha\"\n\
               exit 0\n\
             fi\n\
             echo \"gh: Not Found (HTTP 404)\" >&2\n\
             exit 1\n",
            store.display(),
            counts.display(),
        );
        write_test_executable(&gh_path, &script);
        (gh_path, store, counts)
    }

    #[cfg(unix)]
    #[test]
    fn duplicate_and_case_varied_repositories_and_overlapping_jobs_write_once_per_path() {
        let dir = tempfile::tempdir().expect("dir");
        let manual_readme = workflow(dir.path(), "readme", "/bcode").expect("readme");
        let scheduled_tests = set_schedule(
            &workflow(dir.path(), "tests", "/bcode").expect("tests"),
            Some("tests"),
            Some("0 6 * * 1"),
        )
        .expect("sched tests");
        let key_for =
            |job: &str| format!("repos_org_repo_contents_.github_workflows_agents-{job}.yml");
        let (gh_path, store, counts) = make_stateful_fake_gh(
            dir.path(),
            &[
                (&key_for("readme"), &manual_readme),
                (&key_for("tests"), &scheduled_tests),
            ],
        );
        let gh = gh_path.to_str().expect("utf8");
        let run_init = |repos: &[&str], jobs: &[&str], schedules: &[(&str, Option<&str>)]| {
            let mut eof = std::io::Cursor::new(Vec::<u8>::new());
            let mut env = Env {
                gh,
                input: &mut eof,
                interactive_tty: false,
            };
            let jobs: Vec<String> = jobs.iter().map(|&j| j.to_owned()).collect();
            init_with(
                dir.path(),
                repos.iter().map(|&r| r.to_owned()).collect(),
                &jobs,
                "/bcode",
                &Changes {
                    sign_in: Vec::new(),
                    sign_out: Vec::new(),
                    schedules: schedules
                        .iter()
                        .map(|&(j, c)| (j.to_owned(), c.map(str::to_owned)))
                        .collect(),
                    readers: Vec::new(),
                    max_packages: None,
                },
                &mut env,
            )
        };
        let assert_written_once = |job: &str| -> String {
            assert_eq!(
                std::fs::read_to_string(counts.join(key_for(job))).expect(job),
                "1",
                "expected exactly 1 write for {job}"
            );
            std::fs::read_to_string(store.join(format!("{}.yml", key_for(job)))).expect(job)
        };

        // 1. Repeated and case-varied repositories (including trailing slash alias) write each
        //    workflow exactly once without stale-SHA conflict.
        run_init(
            &["org/repo", "Org/Repo", "ORG/REPO/", "org/repo"],
            &[],
            &[("readme", Some("0 6 * * 1")), ("tests", None)],
        )
        .expect("deduplicated repos must succeed cleanly");
        assert_eq!(
            read_schedule(&assert_written_once("readme")).as_deref(),
            Some("0 6 * * 1")
        );
        assert_eq!(read_schedule(&assert_written_once("tests")), None);

        // 2. Overlapping `--jobs` and `--schedule` on missing workflows plus duplicate `--jobs`
        //    and case-varied repositories write each workflow exactly once.
        run_init(
            &["org/repo", "Org/Repo"],
            &["review", "review", "rustdoc", "security"],
            &[("rustdoc", Some("0 6 * * 1")), ("security", None)],
        )
        .expect("overlapping jobs and schedules must succeed with single PUT each");
        let _ = assert_written_once("review");
        assert_eq!(
            read_schedule(&assert_written_once("rustdoc")).as_deref(),
            Some("0 6 * * 1")
        );
        assert_eq!(read_schedule(&assert_written_once("security")), None);
    }

    #[cfg(unix)]
    #[test]
    fn init_rejects_scheduling_nonconfidential_security_override_and_allows_off() {
        let full_replacement = "\
title = \"Custom security\"
prompt = \"Find security bugs in {package}.\"
edits = [\"src/**\"]
commit = \"fix: security\"
";
        for (job_name, toml) in [
            ("security", "extends = \"security\"\nconfidential = false\n"),
            ("security", full_replacement),
            ("audit", "extends = \"security\"\nconfidential = false\n"),
        ] {
            let dir = tempfile::tempdir().expect("dir");
            let agents_dir = dir.path().join(".github/agents");
            std::fs::create_dir_all(&agents_dir).expect("agents dir");
            std::fs::write(agents_dir.join(format!("{job_name}.toml")), toml).expect("write toml");

            let scheduled_caller = format!(
                "name: \"Security\"\n\
                 on:\n\
                 \x20\x20schedule:\n\
                 \x20\x20\x20\x20- cron: \"0 6 * * 1\"\n\
                 \x20\x20workflow_dispatch:\n\
                 jobs:\n\
                 \x20\x20agents:\n\
                 \x20\x20\x20\x20uses: BSteffaniak/bcode/.github/workflows/agents.yml@master\n\
                 \x20\x20\x20\x20with:\n\
                 \x20\x20\x20\x20\x20\x20job: {job_name}\n\
                 \x20\x20\x20\x20\x20\x20readers: \"alice\"\n"
            );
            let key = format!("repos_org_repo_contents_.github_workflows_agents-{job_name}.yml");
            let (gh_path, store, counts) =
                make_stateful_fake_gh(dir.path(), &[(&key, &scheduled_caller)]);
            let gh = gh_path.to_str().expect("utf8");

            // Enabling/updating a schedule (with or without readers, even paired with `--jobs
            // review`) must fail before writing anything.
            for readers in [Vec::new(), vec!["alice".to_owned()]] {
                let mut eof = std::io::Cursor::new(Vec::<u8>::new());
                let mut env = Env {
                    gh,
                    input: &mut eof,
                    interactive_tty: false,
                };
                let err = init_with(
                    dir.path(),
                    vec!["org/repo".to_owned()],
                    &["review".to_owned()],
                    "/bcode",
                    &Changes {
                        sign_in: Vec::new(),
                        sign_out: Vec::new(),
                        schedules: vec![(job_name.to_owned(), Some("0 6 * * 1".to_owned()))],
                        readers,
                        max_packages: None,
                    },
                    &mut env,
                )
                .expect_err("non-confidential security override must be rejected");
                assert!(err.contains("confidential = true"), "{err}");
            }
            assert_eq!(
                std::fs::read_dir(&counts).expect("counts").count(),
                0,
                "rejected schedule must issue zero PUTs"
            );

            // Interactive schedule menu also refuses to schedule it and issues zero PUTs.
            let mut menu_input = std::io::Cursor::new(b"1\nweekly\n\n".to_vec());
            let mut menu_env = Env {
                gh,
                input: &mut menu_input,
                interactive_tty: true,
            };
            choose_schedules(
                dir.path(),
                &["org/repo".to_owned()],
                &[job_name.to_owned()],
                "/bcode",
                &mut menu_env,
            )
            .expect("interactive loop exits cleanly");
            assert_eq!(
                std::fs::read_dir(&counts).expect("counts").count(),
                0,
                "interactive menu must not write non-confidential security schedule"
            );

            // Turning the schedule OFF still works so an existing schedule can always be disabled.
            let mut eof = std::io::Cursor::new(Vec::<u8>::new());
            let mut off_env = Env {
                gh,
                input: &mut eof,
                interactive_tty: false,
            };
            init_with(
                dir.path(),
                vec!["org/repo".to_owned()],
                &[],
                "/bcode",
                &Changes {
                    sign_in: Vec::new(),
                    sign_out: Vec::new(),
                    schedules: vec![(job_name.to_owned(), None)],
                    readers: Vec::new(),
                    max_packages: None,
                },
                &mut off_env,
            )
            .expect("disabling schedule must still succeed");
            let updated = std::fs::read_to_string(store.join(format!("{key}.yml"))).expect("yml");
            assert_eq!(read_schedule(&updated), None);
        }
    }
}
