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
#[allow(clippy::struct_excessive_bools)] // Independent command-line flags.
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
    /// `fix` only: work directly in the repository instead of a new worktree. By default
    /// `fix` creates a worktree and branch named after the items (such as `fb-7`, suffixed
    /// when taken) as Bcode's worktree configuration and the repository's setup say;
    /// `investigate` changes no files and always works in the repository.
    #[arg(long)]
    pub no_worktree: bool,
    /// Print a prompt for the items and start nothing, not even a worktree, to hand it to
    /// another agent.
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
    let items = load(client, &args.ids).await?;
    let repository = directory(client, args.repo.as_deref(), &items, mode).await?;
    if args.print_prompt {
        let request = WorkRequest {
            mode,
            directory: &repository,
            worktree: None,
            instructions: args.instructions.as_deref(),
        };
        let prompt = feedback::work_prompt(&items, request, None);
        if args.json {
            return print_json(&json!({ "directory": repository, "prompt": prompt }))
                .map(|()| RunOutcome::default());
        }
        print!("{prompt}");
        return Ok(RunOutcome::default());
    }
    // Only fixing changes files, so only fixing gets a worktree of its own.
    let worktree = if mode == WorkMode::Fix && !args.no_worktree {
        Some(
            feedback::create_work_worktree(client, &items, &repository)
                .await
                .map_err(text)?,
        )
    } else {
        None
    };
    let directory = worktree
        .as_ref()
        .map_or_else(|| repository.clone(), |worktree| worktree.path.clone());
    let request = WorkRequest {
        mode,
        directory: &directory,
        worktree: worktree.as_ref(),
        instructions: args.instructions.as_deref(),
    };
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
    let reply = match (args.wait, watcher.as_mut()) {
        (Some(seconds), Some(watcher)) => {
            wait(client, watcher, &started, Duration::from_secs(seconds)).await
        }
        _ => None,
    };
    report(
        &items,
        request,
        &started,
        reply.as_deref(),
        args.json,
        headless,
    )
}

/// The items, each once, in the order given.
async fn load(client: &BcodeClient, ids: &[FeedbackId]) -> Result<Vec<WorkItem>, String> {
    let mut items: Vec<WorkItem> = Vec::with_capacity(ids.len());
    for id in ids {
        if items.iter().any(|work| work.item.id == *id) {
            continue;
        }
        items.push(
            feedback::load_work_item(client, *id)
                .await
                .map_err(|error| format!("{id}: {error}"))?,
        );
    }
    Ok(items)
}

/// Say what started, and ask the host to open the session unless it runs in the background.
fn report(
    items: &[WorkItem],
    request: WorkRequest<'_>,
    started: &feedback::WorkStart,
    reply: Option<&str>,
    json: bool,
    headless: bool,
) -> Result<RunOutcome, String> {
    let session_id = started.session_id;
    let ids: Vec<String> = items.iter().map(|work| work.item.id.to_string()).collect();
    if json {
        print_json(&json!({
            "session_id": session_id,
            "turn_id": started.turn_id,
            "mode": request.mode.verb(),
            "items": ids,
            "directory": request.directory,
            "worktree": request.worktree.map(|worktree| json!({
                "path": worktree.path,
                "branch": worktree.branch,
                "repository": worktree.repository,
            })),
            "reply": reply,
        }))?;
        return Ok(RunOutcome::default());
    }
    if let Some(worktree) = request.worktree {
        println!(
            "Created worktree {}{} from {}",
            worktree.path.display(),
            worktree
                .branch
                .as_deref()
                .map(|branch| format!(" on branch {branch}"))
                .unwrap_or_default(),
            worktree.repository.display()
        );
    }
    println!(
        "Started session {session_id} to {} {} in {}",
        request.mode.verb(),
        ids.join(", "),
        request.directory.display()
    );
    if !headless {
        return Ok(RunOutcome {
            open_session: Some(session_id),
        });
    }
    println!("  Follow it:  bcode tui {session_id}");
    if let Some(reply) = reply {
        println!("\n{reply}\n");
    }
    match request.mode {
        WorkMode::Fix => println!(
            "  When the agent marks an item resolved it appears in `feedback inbox` to verify."
        ),
        WorkMode::Investigate => {
            println!("  Its findings are recorded as notes: `feedback history <id>`.");
        }
    }
    Ok(RunOutcome::default())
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
