//! `bcode inbox`: list what is waiting and act on it from the command line.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use bcode_inbox_plugin_models::{
    AttentionAction, AttentionGroup, AttentionItem, AttentionSource, InboxSnapshot,
};
use bcode_plugin_sdk::{
    StaticCliFuture, StaticCliHostAction, StaticCliOutcome, StaticCliRegistration,
};
use bcode_session_models::SessionId;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};

use crate::actions::{Decision, decide, find_item};
use crate::collect::collect;
use crate::error::InboxError;
use crate::source::{DaemonSource, InboxSource};

/// The workflow surface and its target option (owned by the workflow plugin).
const WORKFLOW_SURFACE_KIND: &str = bcode_workflow_plugin_models::SURFACE_KIND;
const WORKFLOW_TARGET_OPTION: &str = bcode_workflow_plugin_models::SURFACE_TARGET_OPTION;

#[derive(Debug, Parser)]
#[command(
    name = "inbox",
    about = "List permissions, questions and workflow gates waiting on you, and act on them",
    long_about = "List everything pending in the daemon: permission requests, questions and \
                  forms tools are waiting on, and workflow gates. Items related to --session \
                  (the session, its child sessions and the workflow runs it started) are \
                  listed first; oldest first within a group. Every action is resolved through \
                  the item's own source."
)]
struct InboxCli {
    /// Session whose items are listed first: the session, its children and its workflow runs.
    #[arg(long, global = true, value_name = "SESSION_ID")]
    session: Option<SessionId>,
    #[command(subcommand)]
    command: Option<InboxCommand>,
    /// Print the inbox as JSON (`InboxSnapshot`, contract version 1).
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Subcommand)]
enum InboxCommand {
    /// Show one item in full, including complete tool arguments.
    Show {
        /// Item id (or a unique prefix, or a permission/exchange id).
        id: String,
        /// Print the item as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Approve a permission request or a workflow approval gate.
    Approve {
        /// Item id (or a unique prefix, or a permission id).
        id: String,
        /// Remember the decision as policy, as `bcode permission approve --remember`.
        #[arg(long)]
        remember: bool,
    },
    /// Deny a permission request or a workflow approval gate.
    Deny {
        /// Item id (or a unique prefix, or a permission id).
        id: String,
    },
    /// Answer a workflow input gate.
    Answer {
        /// Item id (or a unique prefix).
        id: String,
        /// The answer, sent as a JSON string.
        #[arg(required_unless_present = "json", conflicts_with = "json")]
        text: Option<String>,
        /// The answer as a JSON value, for gates whose schema wants more than a string.
        #[arg(long, value_name = "VALUE")]
        json: Option<String>,
    },
    /// Open the session an item comes from (or, with --run, its workflow run).
    Open {
        /// Item id (or a unique prefix, or a permission/exchange id).
        id: String,
        /// Open the item's workflow run instead of its session.
        #[arg(long)]
        run: bool,
    },
}

pub fn registration() -> StaticCliRegistration {
    StaticCliRegistration {
        requires_daemon: |_| true,
        command: InboxCli::command,
        invoke,
        invoke_with_execution: None,
    }
}

fn invoke(matches: clap::ArgMatches) -> StaticCliFuture {
    Box::pin(async move {
        let cli = InboxCli::from_arg_matches(&matches).map_err(|error| error.to_string())?;
        let source = DaemonSource::default_endpoint();
        let outcome = run(&source, cli, now_ms()).await?;
        std::io::Write::write_all(&mut std::io::stdout(), outcome.stdout.as_bytes())
            .map_err(|error| error.to_string())?;
        Ok(StaticCliOutcome {
            host_action: outcome.host_action,
        })
    })
}

/// What one invocation prints and asks the host to do.
#[derive(Debug, Default)]
struct Outcome {
    stdout: String,
    host_action: Option<StaticCliHostAction>,
}

impl Outcome {
    const fn text(stdout: String) -> Self {
        Self {
            stdout,
            host_action: None,
        }
    }
}

async fn run(source: &dyn InboxSource, cli: InboxCli, now_ms: u64) -> Result<Outcome, InboxError> {
    let snapshot = collect(source, cli.session).await?;
    let Some(command) = cli.command else {
        return if cli.json {
            json(&snapshot).map(Outcome::text)
        } else {
            Ok(Outcome::text(render_list(&snapshot, now_ms)))
        };
    };
    match command {
        InboxCommand::Show { id, json: as_json } => {
            let item = find_item(&snapshot, &id)?;
            if as_json {
                json(item).map(Outcome::text)
            } else {
                Ok(Outcome::text(render_item(item, now_ms)))
            }
        }
        InboxCommand::Approve { id, remember } => {
            let item = find_item(&snapshot, &id)?;
            let message = decide(source, item, Decision::Approve { remember }).await?;
            Ok(Outcome::text(format!("{message}\n")))
        }
        InboxCommand::Deny { id } => {
            let item = find_item(&snapshot, &id)?;
            let message = decide(source, item, Decision::Deny).await?;
            Ok(Outcome::text(format!("{message}\n")))
        }
        InboxCommand::Answer { id, text, json } => {
            let item = find_item(&snapshot, &id)?;
            let value = match (json, text) {
                (Some(json), _) => serde_json::from_str(&json).map_err(|error| {
                    InboxError::new(format!(
                        "--json must be a JSON value ({error}); to send plain text, pass it \
                         without --json: `bcode inbox answer {} <text>`",
                        item.id
                    ))
                })?,
                (None, Some(text)) => serde_json::Value::String(text),
                (None, None) => {
                    return Err(InboxError::new(
                        "give an answer: `bcode inbox answer <id> <text>` or `--json <value>`",
                    ));
                }
            };
            let message = decide(source, item, Decision::Answer(value)).await?;
            Ok(Outcome::text(format!("{message}\n")))
        }
        InboxCommand::Open { id, run } => {
            let item = find_item(&snapshot, &id)?;
            open(item, run).map(|host_action| Outcome {
                stdout: String::new(),
                host_action: Some(host_action),
            })
        }
    }
}

fn open(item: &AttentionItem, run: bool) -> Result<StaticCliHostAction, InboxError> {
    if run {
        let Some(workflow) = &item.workflow else {
            return Err(InboxError::new(format!(
                "{} does not belong to a workflow run; open its session with `bcode inbox open {}`",
                item.id, item.id
            )));
        };
        return Ok(StaticCliHostAction::OpenTuiSurface {
            surface_kind: WORKFLOW_SURFACE_KIND.to_owned(),
            repo_path: None,
            options: BTreeMap::from([(WORKFLOW_TARGET_OPTION.to_owned(), workflow.run_id.clone())]),
        });
    }
    match item.session_id {
        Some(session_id) if item.allows(AttentionAction::OpenSession) => {
            Ok(StaticCliHostAction::OpenSessionTui { session_id })
        }
        _ => Err(InboxError::new(match &item.workflow {
            Some(_) => format!(
                "{} has no session to open; open its workflow run with `bcode inbox open {} --run`",
                item.id, item.id
            ),
            None => format!("{} has no session to open", item.id),
        })),
    }
}

fn json<T: serde::Serialize + ?Sized>(value: &T) -> Result<String, InboxError> {
    serde_json::to_string_pretty(value)
        .map(|text| format!("{text}\n"))
        .map_err(|error| InboxError::new(format!("could not encode JSON: {error}")))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// `1m`, `3h`, `2d` from milliseconds.
pub fn age(now_ms: u64, since_ms: u64) -> String {
    let seconds = now_ms.saturating_sub(since_ms) / 1000;
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m", seconds / 60),
        3600..86_400 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86_400),
    }
}

/// The group heading for `group`.
pub fn group_heading(snapshot: &InboxSnapshot, group: AttentionGroup) -> String {
    match (group, snapshot.viewer_session_id) {
        (AttentionGroup::Mine, _) => "Related to this session".to_owned(),
        (AttentionGroup::Other, Some(_)) => "Everything else".to_owned(),
        (AttentionGroup::Other, None) => "Waiting".to_owned(),
    }
}

/// Where an item comes from, in one line.
pub fn origin(item: &AttentionItem) -> String {
    let mut parts = Vec::new();
    match (&item.session_name, item.session_id) {
        (Some(name), Some(id)) => parts.push(format!("session \"{name}\" ({id})")),
        (None, Some(id)) => parts.push(format!("session {id}")),
        _ => {}
    }
    if let Some(workflow) = &item.workflow {
        let mut text = format!(
            "workflow {} run {}",
            workflow.definition.as_deref().unwrap_or("?"),
            workflow.run_id
        );
        if let Some(step) = &workflow.step_key {
            let _ = write!(text, " step {step}");
        }
        parts.push(text);
    }
    if let Some(relation) = item.relation {
        parts.push(format!("via {}", relation.describe()));
    }
    parts.join(" · ")
}

/// The commands that act on `item`.
fn action_hints(item: &AttentionItem) -> Vec<String> {
    let id = &item.id;
    item.actions
        .iter()
        .map(|action| match action {
            AttentionAction::Approve => format!("bcode inbox approve {id}"),
            AttentionAction::ApproveAndRemember => format!("bcode inbox approve {id} --remember"),
            AttentionAction::Deny => format!("bcode inbox deny {id}"),
            AttentionAction::Answer => format!("bcode inbox answer {id} <text>"),
            AttentionAction::OpenSession => format!("bcode inbox open {id}"),
            AttentionAction::OpenRun => format!("bcode inbox open {id} --run"),
            AttentionAction::RespondInSession => match &item.source {
                AttentionSource::Question { exchange_id, .. } => {
                    format!("bcode interaction respond {exchange_id} --payload <file>")
                }
                _ => format!("bcode inbox open {id}"),
            },
        })
        .collect()
}

fn render_list(snapshot: &InboxSnapshot, now_ms: u64) -> String {
    let mut out = String::new();
    if snapshot.items.is_empty() {
        out.push_str("Nothing is waiting on you.\n");
    }
    let mut current = None;
    for item in &snapshot.items {
        if current != Some(item.group) {
            current = Some(item.group);
            let count = snapshot
                .items
                .iter()
                .filter(|other| other.group == item.group)
                .count();
            if !out.is_empty() {
                out.push('\n');
            }
            let _ = writeln!(out, "{} ({count})", group_heading(snapshot, item.group));
        }
        let age = item
            .since_ms
            .map(|since| format!("  {} ago", age(now_ms, since)))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "  {}  [{}]  {}{age}",
            item.id,
            item.kind.label(),
            item.summary
        );
        let origin = origin(item);
        if !origin.is_empty() {
            let _ = writeln!(out, "      {origin}");
        }
        for hint in action_hints(item) {
            let _ = writeln!(out, "      $ {hint}");
        }
    }
    for diagnostic in &snapshot.diagnostics {
        let _ = writeln!(out, "note: {diagnostic}");
    }
    out
}

fn render_item(item: &AttentionItem, now_ms: u64) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{}  [{}]", item.id, item.kind.label());
    let _ = writeln!(out, "{}", item.summary);
    let origin = origin(item);
    if !origin.is_empty() {
        let _ = writeln!(out, "From: {origin}");
    }
    if let Some(since) = item.since_ms {
        let _ = writeln!(
            out,
            "Waiting: {} (since the run started)",
            age(now_ms, since)
        );
    }
    let _ = writeln!(out, "\n{}\n", item.detail);
    let _ = writeln!(out, "Actions:");
    for hint in action_hints(item) {
        let _ = writeln!(out, "  $ {hint}");
    }
    out
}

#[cfg(test)]
#[path = "cli_tests.rs"]
mod tests;
