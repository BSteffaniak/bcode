//! `feedback fix` and `feedback investigate`: start an agent session on items.

use std::collections::BTreeMap;
use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use bcode_client::BcodeClient;
use bcode_feedback_client as feedback;
use bcode_feedback_models::{FeedbackId, MAX_WORK_ITEMS, REPOS_CONFIG_KEY};
use bcode_session_models::TurnExecutionOptions;
use clap::Args;
use feedback::{WorkItem, WorkMode, WorkRequest};
use serde_json::json;

use crate::{Execution, RunOutcome, text};

/// Arguments of `feedback fix` and `feedback investigate`.
#[derive(Debug, Args)]
pub struct WorkArgs {
    /// Item ids, such as fb-12. Several items share one session, worked on in order.
    #[arg(required = true, num_args = 1..=MAX_WORK_ITEMS)]
    pub ids: Vec<FeedbackId>,
    /// Repository to work in, such as `.` for this directory. Defaults to the repository
    /// configured for the items' application in
    /// `[plugins.config."bcode.feedback".repos]`.
    #[arg(long, value_name = "PATH")]
    pub repo: Option<PathBuf>,
    /// Your direction for the agent, such as an approach to take or what to leave alone.
    #[arg(long, short = 'm', value_name = "TEXT")]
    pub instructions: Option<String>,
    /// Start the session in the background and print its id instead of opening it.
    #[arg(long)]
    pub headless: bool,
    /// With --headless, wait for the agent's first turn to end and print its reply, for up
    /// to SECS seconds (default 1800).
    #[arg(
        long,
        value_name = "SECS",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "1800",
        requires = "headless"
    )]
    pub wait: Option<u64>,
    /// Print the prompt the agent would get and start nothing, to hand it to another agent.
    #[arg(long, conflicts_with_all = ["headless", "wait"])]
    pub print_prompt: bool,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

/// Start a session working on the items, or print its prompt.
pub async fn work(
    client: &BcodeClient,
    args: WorkArgs,
    mode: WorkMode,
    execution: Execution,
) -> Result<RunOutcome, String> {
    let mut items = Vec::with_capacity(args.ids.len());
    for id in &args.ids {
        if items.iter().any(|work: &WorkItem| work.item.id == *id) {
            continue;
        }
        items.push(
            feedback::load_work_item(client, *id)
                .await
                .map_err(|error| format!("{id}: {error}"))?,
        );
    }
    let directory = directory(client, args.repo.as_deref(), &items, mode).await?;
    let request = WorkRequest {
        mode,
        directory: &directory,
        instructions: args.instructions.as_deref(),
    };
    if args.print_prompt {
        let prompt = feedback::work_prompt(&items, request, None);
        if args.json {
            return print_json(&json!({ "directory": directory, "prompt": prompt }))
                .map(|()| RunOutcome::default());
        }
        print!("{prompt}");
        return Ok(RunOutcome::default());
    }
    // Opening the session needs a terminal; without one it runs in the background.
    let headless = args.headless || args.json || !std::io::stdout().is_terminal();
    let session_id = feedback::create_work_session(client, &items, mode, &directory)
        .await
        .map_err(text)?;
    let mut watcher = match args.wait {
        Some(_) => Some(
            client
                .watch_session(session_id, 0)
                .await
                .map_err(|error| format!("watching session {session_id}: {error}"))?,
        ),
        None => None,
    };
    let started = feedback::submit_work(
        client,
        session_id,
        &items,
        request,
        TurnExecutionOptions {
            permission_mode: execution.permission_mode,
            tools: execution.tools,
            ..TurnExecutionOptions::default()
        },
    )
    .await
    .map_err(text)?;
    for (id, error) in &started.unnoted {
        eprintln!("{id}: could not note the session on the item: {error}");
    }
    let ids: Vec<String> = items.iter().map(|work| work.item.id.to_string()).collect();
    let reply = match (args.wait, watcher.as_mut()) {
        (Some(seconds), Some(watcher)) => {
            wait(client, watcher, &started, Duration::from_secs(seconds)).await
        }
        _ => None,
    };
    if args.json {
        print_json(&json!({
            "session_id": session_id,
            "turn_id": started.turn_id,
            "mode": mode.verb(),
            "items": ids,
            "directory": directory,
            "reply": reply,
        }))?;
        return Ok(RunOutcome::default());
    }
    println!(
        "Started session {session_id} to {} {} in {}",
        mode.verb(),
        ids.join(", "),
        directory.display()
    );
    if headless {
        println!("  Follow it:  bcode tui {session_id}");
        if let Some(reply) = reply {
            println!("\n{reply}\n");
        }
        match mode {
            WorkMode::Fix => println!(
                "  When the agent marks an item resolved it appears in `feedback inbox` to verify."
            ),
            WorkMode::Investigate => {
                println!("  Its findings are recorded as notes: `feedback history <id>`.");
            }
        }
        return Ok(RunOutcome::default());
    }
    Ok(RunOutcome {
        open_session: Some(session_id),
    })
}

/// The agent's reply to the session's first turn, waiting up to `timeout`.
async fn wait(
    client: &BcodeClient,
    watcher: &mut bcode_client::SessionWatcher,
    started: &feedback::WorkStart,
    timeout: Duration,
) -> Option<String> {
    let receipt = feedback::IntakeReceipt {
        session_id: started.session_id,
        turn_id: started.turn_id.clone(),
        accepted_event_sequence: started.accepted_event_sequence,
    };
    match feedback::wait_for_reply(client, watcher, &receipt, timeout).await {
        Ok(reply) => Some(reply),
        Err(error) => {
            eprintln!("{}: {error}", started.session_id);
            None
        }
    }
}

/// The repository to work in: `--repo`, or the one configured for the items' application.
async fn directory(
    client: &BcodeClient,
    repo: Option<&Path>,
    items: &[WorkItem],
    mode: WorkMode,
) -> Result<PathBuf, String> {
    if let Some(repo) = repo {
        return existing_directory(repo, "--repo");
    }
    let mut configured: BTreeMap<String, Option<String>> = BTreeMap::new();
    for work in items {
        if !configured.contains_key(&work.item.app) {
            let path = feedback::app_repository(client, &work.item.app)
                .await
                .map_err(text)?;
            configured.insert(work.item.app.clone(), path);
        }
    }
    let missing: Vec<&str> = configured
        .iter()
        .filter(|(_, path)| path.is_none())
        .map(|(app, _)| app.as_str())
        .collect();
    if !missing.is_empty() {
        return Err(unconfigured_message(items, &missing, mode));
    }
    let mut paths: Vec<PathBuf> = configured
        .values()
        .flatten()
        .map(|path| expand_home(path))
        .collect();
    paths.sort();
    paths.dedup();
    match paths.as_slice() {
        [only] => existing_directory(
            only,
            &format!("the repository configured for {}", items[0].item.app),
        ),
        _ => Err(format!(
            "these items are about applications in different repositories ({}); work on them \
             separately or pass --repo",
            configured.keys().cloned().collect::<Vec<_>>().join(", ")
        )),
    }
}

/// How to choose a repository, when none was given or configured.
pub fn unconfigured_message(items: &[WorkItem], missing: &[&str], mode: WorkMode) -> String {
    let ids: Vec<String> = items.iter().map(|work| work.item.id.to_string()).collect();
    let apps = missing.join(", ");
    let example = missing.first().copied().unwrap_or("app");
    format!(
        "no repository is configured for {apps}, so it is not clear where to work on {}.\n\
         Pass one:           feedback {} {} --repo <path>   (--repo . for this directory)\n\
         Or configure it:    [plugins.config.\"bcode.feedback\".{REPOS_CONFIG_KEY}]\n\
         \x20                   {example} = \"/path/to/{example}\"",
        ids.join(", "),
        mode.verb(),
        ids.join(" "),
    )
}

fn existing_directory(path: &Path, what: &str) -> Result<PathBuf, String> {
    let absolute =
        std::path::absolute(path).map_err(|error| format!("{}: {error}", path.display()))?;
    if !absolute.is_dir() {
        return Err(format!("{what} {} is not a directory", absolute.display()));
    }
    Ok(absolute)
}

/// `path` with a leading `~/` replaced by the home directory.
pub fn expand_home(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => Path::new(&home).join(rest),
        _ => PathBuf::from(path),
    }
}

fn print_json(value: &impl serde::Serialize) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value).map_err(|error| error.to_string())?;
    println!("{text}");
    Ok(())
}
