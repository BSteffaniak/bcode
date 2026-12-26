//! Statically bundled Worktree CLI contribution.

use bcode_plugin_sdk::path::display_from_current_dir;
use bcode_plugin_sdk::{StaticCliFuture, StaticCliRegistration};
use bcode_worktree_models::{
    WORKTREE_IDLE_SESSIONS_CODE, WorktreeBaseRef, WorktreeCreateRequest, WorktreeListRequest,
    WorktreeRemoveRequest, WorktreeRemoveResponse,
};
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use std::io::IsTerminal as _;
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(name = "worktree", about = "Manage Git worktrees")]
struct WorktreeCli {
    #[command(subcommand)]
    command: WorktreeCliCommand,
}

#[derive(Debug, Subcommand)]
enum WorktreeCliCommand {
    List(WorktreeListArgs),
    Create(WorktreeCreateArgs),
    Attach {
        session_id: bcode_session_models::SessionId,
        path: PathBuf,
    },
    Remove(WorktreeRemoveArgs),
}

#[derive(Debug, Args)]
struct WorktreeListArgs {
    #[arg(long)]
    repo: Option<PathBuf>,
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
#[allow(clippy::struct_excessive_bools)]
struct WorktreeCreateArgs {
    name: String,
    #[arg(long)]
    repo: Option<PathBuf>,
    #[arg(long)]
    path: Option<PathBuf>,
    #[arg(long)]
    session: Option<bcode_session_models::SessionId>,
    #[arg(long)]
    new_session: bool,
    #[arg(long)]
    branch: Option<String>,
    #[arg(long)]
    new_branch: Option<String>,
    #[arg(long, value_enum)]
    base: Option<WorktreeCliBaseRef>,
    /// Start at this commit, tag, or stash entry instead of a branch or base.
    #[arg(long, conflicts_with_all = ["branch", "base"])]
    revision: Option<String>,
    #[arg(long)]
    detach: bool,
    #[arg(long)]
    force: bool,
    #[arg(long)]
    no_setup: bool,
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct WorktreeRemoveArgs {
    path: PathBuf,
    #[arg(long)]
    repo: Option<PathBuf>,
    /// Discard uncommitted, ignored or unretained work. Sessions that use the worktree still
    /// block its removal.
    #[arg(long)]
    force: bool,
    /// Do not ask when idle sessions lose their directory.
    #[arg(long)]
    yes: bool,
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum WorktreeCliBaseRef {
    Auto,
    DefaultBranch,
    Head,
}

pub fn registration() -> StaticCliRegistration {
    StaticCliRegistration {
        requires_daemon: |_| true,
        command: WorktreeCli::command,
        invoke,
        invoke_with_execution: None,
    }
}

fn invoke(matches: clap::ArgMatches) -> StaticCliFuture {
    Box::pin(async move {
        let cli = WorktreeCli::from_arg_matches(&matches).map_err(|error| error.to_string())?;
        run(cli.command).await?;
        Ok(bcode_plugin_sdk::StaticCliOutcome::default())
    })
}

async fn run(command: WorktreeCliCommand) -> Result<(), String> {
    let client = bcode_client::BcodeClient::default_endpoint();
    match command {
        WorktreeCliCommand::List(args) => list(&client, args).await?,
        WorktreeCliCommand::Create(args) => create(&client, args).await?,
        WorktreeCliCommand::Attach { session_id, path } => {
            let session = client
                .change_session_working_directory(session_id, path)
                .await
                .map_err(|error| error.to_string())?;
            println!(
                "{}\t{}",
                session.id,
                display_from_current_dir(&session.working_directory)
            );
        }
        WorktreeCliCommand::Remove(args) => remove(&client, args).await?,
    }
    Ok(())
}

async fn list(client: &bcode_client::BcodeClient, args: WorktreeListArgs) -> Result<(), String> {
    let response = client
        .list_worktrees(WorktreeListRequest { cwd: args.repo })
        .await
        .map_err(|error| error.to_string())?;
    if args.json {
        println!("{}", json(&response)?);
    } else {
        println!("repo\t{}", display_from_current_dir(&response.repo_root));
        for worktree in response.worktrees {
            let marker = if worktree.is_main { "main" } else { "linked" };
            let branch = worktree.branch.unwrap_or_else(|| "<detached>".to_owned());
            let commit = worktree.commit.unwrap_or_else(|| "-".to_owned());
            println!(
                "{}\t{}\t{}\t{}",
                marker,
                branch,
                commit,
                display_from_current_dir(&worktree.path)
            );
        }
    }
    Ok(())
}

async fn create(
    client: &bcode_client::BcodeClient,
    args: WorktreeCreateArgs,
) -> Result<(), String> {
    let response = client
        .create_worktree(WorktreeCreateRequest {
            name: args.name,
            cwd: args.repo,
            path: args.path,
            branch: args.branch,
            new_branch: args.new_branch,
            base_ref: args.base.map(WorktreeCliBaseRef::into_model),
            revision: args.revision,
            detach: args.detach,
            force: args.force,
            attach_session_id: args.session,
            new_session: args.new_session,
            no_setup: args.no_setup,
            unique_name: false,
        })
        .await
        .map_err(|error| error.to_string())?;
    if args.json {
        println!("{}", json(&response)?);
    } else {
        println!("created\t{}", display_from_current_dir(&response.path));
        if let Some(branch) = response.branch {
            println!("branch\t{branch}");
        }
        if let Some(session) = response.session {
            println!("session\t{}", session.id);
        }
        for warning in response.warnings {
            eprintln!("warning: {warning}");
        }
    }
    Ok(())
}

async fn remove(
    client: &bcode_client::BcodeClient,
    args: WorktreeRemoveArgs,
) -> Result<(), String> {
    let removed = remove_confirmed(
        args,
        |request| client.remove_worktree(request),
        std::io::stdin().is_terminal(),
        confirm_on_terminal,
    )
    .await?;
    println!("{}", removed.output);
    for note in removed.notes {
        eprintln!("{note}");
    }
    Ok(())
}

/// What a removal prints.
struct Removed {
    /// For standard output, which scripts read.
    output: String,
    /// For standard error.
    notes: Vec<String>,
}

/// Remove a worktree with `send`. Without `--yes`, `confirm` answers the question whether idle
/// sessions may lose their directory; without a `terminal`, the removal fails instead.
async fn remove_confirmed<F>(
    args: WorktreeRemoveArgs,
    send: impl Fn(WorktreeRemoveRequest) -> F,
    terminal: bool,
    confirm: impl FnOnce(&str) -> Result<bool, String>,
) -> Result<Removed, String>
where
    F: Future<Output = Result<WorktreeRemoveResponse, bcode_client::ClientError>>,
{
    let mut request = WorktreeRemoveRequest {
        cwd: args.repo,
        path: args.path,
        force: args.force,
        refuse_idle_sessions: !args.yes,
    };
    let mut result = send(request.clone()).await;
    if let Err(bcode_client::ClientError::Server { code, message }) = &result
        && code == WORKTREE_IDLE_SESSIONS_CODE
    {
        if !terminal {
            return Err(format!("{message}. Pass --yes to remove the worktree"));
        }
        if !confirm(message)? {
            return Err("the worktree was not removed".to_owned());
        }
        request.refuse_idle_sessions = false;
        result = send(request).await;
    }
    let response = result.map_err(|error| error.to_string())?;
    Ok(if args.json {
        Removed {
            output: json(&response)?,
            notes: Vec::new(),
        }
    } else {
        Removed {
            output: format!("removed\t{}", display_from_current_dir(&response.path)),
            notes: response.session_notes(),
        }
    })
}

fn confirm_on_terminal(message: &str) -> Result<bool, String> {
    eprint!("{message}\nRemove the worktree? [y/N] ");
    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .map_err(|error| error.to_string())?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

impl WorktreeCliBaseRef {
    const fn into_model(self) -> WorktreeBaseRef {
        match self {
            Self::Auto => WorktreeBaseRef::Auto,
            Self::DefaultBranch => WorktreeBaseRef::DefaultBranch,
            Self::Head => WorktreeBaseRef::Head,
        }
    }
}

fn json(value: &impl serde::Serialize) -> Result<String, String> {
    serde_json::to_string_pretty(value).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exposes_typed_subcommands() {
        let matches = WorktreeCli::command()
            .try_get_matches_from(["worktree", "create", "feature", "--new-session"])
            .expect("worktree command should parse");
        let cli = WorktreeCli::from_arg_matches(&matches).expect("matches should decode");

        assert!(matches!(
            cli.command,
            WorktreeCliCommand::Create(WorktreeCreateArgs {
                name,
                new_session: true,
                ..
            }) if name == "feature"
        ));
    }

    /// Remove a worktree with an idle session. Returns the result and how often the daemon was
    /// asked.
    fn removal(
        arguments: &[&str],
        terminal: bool,
        answer: bool,
    ) -> (Result<Removed, String>, usize) {
        let command = [&["worktree", "remove", "/work/feature"][..], arguments].concat();
        let matches = WorktreeCli::command()
            .try_get_matches_from(command)
            .expect("worktree command should parse");
        let WorktreeCliCommand::Remove(args) = WorktreeCli::from_arg_matches(&matches)
            .expect("matches should decode")
            .command
        else {
            panic!("a removal");
        };
        let asked = std::cell::Cell::new(0);
        let send = |request: WorktreeRemoveRequest| {
            asked.set(asked.get() + 1);
            std::future::ready(if request.refuse_idle_sessions {
                Err(bcode_client::ClientError::Server {
                    code: WORKTREE_IDLE_SESSIONS_CODE.to_owned(),
                    message: "it names idle work".to_owned(),
                })
            } else {
                Ok(WorktreeRemoveResponse {
                    path: request.path,
                    idle_sessions: vec![bcode_worktree_models::WorktreeSession {
                        id: bcode_session_models::SessionId::new(),
                        title: Some("idle work".to_owned()),
                    }],
                    unreadable_sessions: Vec::new(),
                })
            })
        };
        let confirm = |question: &str| {
            assert!(question.contains("idle work"), "{question}");
            Ok(answer)
        };
        let mut result = std::pin::pin!(remove_confirmed(args, send, terminal, confirm));
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        let std::task::Poll::Ready(result) = result.as_mut().poll(&mut context) else {
            panic!("the answers are ready");
        };
        (result, asked.get())
    }

    #[test]
    fn a_removal_asks_about_idle_sessions_and_needs_yes_without_a_terminal() {
        let (refused, asked) = removal(&[], false, true);
        let message = refused.err().expect("nobody can answer");
        assert!(message.contains("idle work"), "{message}");
        assert!(message.contains("--yes"), "{message}");
        assert_eq!(asked, 1);

        let (declined, asked) = removal(&[], true, false);
        assert!(declined.is_err());
        assert_eq!(asked, 1);

        assert!(removal(&[], true, true).0.is_ok());
        assert_eq!(removal(&["--yes"], false, false).1, 1);
    }

    #[test]
    fn plain_output_is_one_line_and_names_sessions_on_standard_error() {
        let removed = removal(&["--yes"], false, false).0.expect("removed");
        assert!(
            removed.output.starts_with("removed\t"),
            "{}",
            removed.output
        );
        assert_eq!(removed.output.lines().count(), 1);
        assert!(removed.notes[0].contains("idle work"));

        let removed = removal(&["--yes", "--json"], false, false)
            .0
            .expect("removed");
        assert!(removed.output.contains("idle_sessions"));
        assert_eq!(removed.notes, Vec::<String>::new());
    }
}
