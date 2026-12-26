//! Running parsed commands against a host.

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use bcode_workflow_ui::models::{
    NodeStatus, RunId, RunStatus, SignalDelivery, SignalKey, StepKey, TaskId, TriggerEventOutcome,
    TriggerHealth, has_errors,
};
use bcode_workflow_ui::ui_models::FeedState;
use bcode_workflow_ui::ui_models::{
    AbortTarget, BlockedChange, BlockedSteps, RunSnapshot, SignalTarget, StartRun, TaskTarget,
    blocked_lines, unblocked_line,
};
use bcode_workflow_ui::{Feed, FeedEvent, HostError, RunOptions, UiOptions, WorkflowUiHost};
use serde_json::Value;
use tokio::time::Instant;

use crate::{Outcome, Output, WorkflowCliHost, WorkflowsCommand};

/// The tools to pre-approve for a run of `definition`: exactly the ones named with
/// `--pre-approve`, or the ones the permission preview lists with `--pre-approve-listed`;
/// none otherwise. Without either flag the preview is printed (unless `quiet`) with the flag
/// that pre-approves its tools: pre-approving is never the default.
async fn choose_pre_approvals<H: WorkflowCliHost + ?Sized>(
    host: &H,
    definition: &str,
    named: &[String],
    listed: bool,
    quiet: bool,
    err: &mut (dyn Write + Send),
) -> Result<Vec<String>> {
    use bcode_workflow_ui::ui_models::approvals::parse_tool_list;
    let named = parse_tool_list(named);
    if !named.is_empty() {
        line(
            err,
            &format!("pre-approved for this run: {}", named.join(", ")),
        )?;
        return Ok(named);
    }
    let preview = match host.preview_approvals(definition.to_owned()).await {
        Ok(preview) => preview,
        Err(error) if listed => return Err(host_failure("permission preview", &error)),
        // The preview is advice; a host without it launches as usual.
        Err(_) => return Ok(Vec::new()),
    };
    if listed {
        let tools = preview.tools();
        if tools.is_empty() {
            line(
                err,
                "the permission preview lists no tools; nothing was pre-approved",
            )?;
        } else {
            line(
                err,
                &format!("pre-approved for this run: {}", tools.join(", ")),
            )?;
        }
        return Ok(tools);
    }
    if !quiet && !preview.tools().is_empty() {
        let relaunch = format!(
            "add --pre-approve-listed (or --pre-approve {})",
            preview.tools().join(",")
        );
        for text in preview.lines(Some(&relaunch)) {
            line(err, &text)?;
        }
    }
    Ok(Vec::new())
}

/// A failed command: its outcome and what to tell the user.
struct Failure(Outcome, String);

type Result<T> = std::result::Result<T, Failure>;

fn host_failure(what: &str, error: &HostError) -> Failure {
    let outcome = if error.is_rejection() {
        Outcome::Usage
    } else {
        Outcome::Infrastructure
    };
    Failure(outcome, format!("{what}: {error}"))
}

fn usage(message: impl Into<String>) -> Failure {
    Failure(Outcome::Usage, message.into())
}

/// The outcome a run's final status maps to; `None` while it is active.
const fn run_outcome(status: RunStatus) -> Option<Outcome> {
    match status {
        RunStatus::Active => None,
        RunStatus::Completed => Some(Outcome::Completed),
        RunStatus::Failed | RunStatus::Faulted | RunStatus::Orphaned => Some(Outcome::Failed),
        RunStatus::Aborted => Some(Outcome::Aborted),
    }
}

/// The next snapshot of `feed`; a closed or disconnected feed is an infrastructure failure.
async fn next_snapshot<T>(feed: &mut Feed<T>, what: &str) -> Result<T> {
    loop {
        match feed.events.recv().await {
            Some(FeedEvent::Snapshot(snapshot)) => return Ok(snapshot),
            Some(FeedEvent::State(FeedState::Disconnected { reason })) => {
                return Err(Failure(
                    Outcome::Infrastructure,
                    format!("{what}: disconnected ({reason})"),
                ));
            }
            Some(FeedEvent::State(_)) => {}
            None => {
                return Err(Failure(
                    Outcome::Infrastructure,
                    format!("{what}: the feed closed"),
                ));
            }
        }
    }
}

/// How long a followed run may stay disconnected before the command gives up.
const RECONNECT_WAIT: Duration = Duration::from_secs(60);

/// A connection that was lost and may come back.
struct Lost {
    /// The latest reason.
    reason: String,
    /// When to give up.
    until: Instant,
}

/// A feed that is followed through passing disconnects: the feed's host reconnects on its own
/// and then sends a full snapshot.
struct Followed<T> {
    feed: Feed<T>,
    what: String,
    lost: Option<Lost>,
}

impl<T> Followed<T> {
    /// The next snapshot. Fails once the feed closed, or was disconnected for
    /// [`RECONNECT_WAIT`]. Unless `quiet`, says so when a first attempt to reconnect failed.
    async fn next(&mut self, quiet: bool, err: &mut (dyn Write + Send)) -> Result<T> {
        loop {
            let event = match &self.lost {
                Some(lost) => tokio::time::timeout_at(lost.until, self.feed.events.recv())
                    .await
                    .unwrap_or(None),
                None => self.feed.events.recv().await,
            };
            match event {
                Some(FeedEvent::Snapshot(snapshot)) => {
                    self.lost = None;
                    return Ok(snapshot);
                }
                Some(FeedEvent::State(FeedState::Disconnected { reason })) => {
                    let until = self.lost.as_ref().map(|lost| lost.until);
                    if until.is_some() && !quiet {
                        line(
                            err,
                            &format!("{}: disconnected ({reason}); reconnecting", self.what),
                        )?;
                    }
                    self.lost = Some(Lost {
                        reason,
                        until: until.unwrap_or_else(|| Instant::now() + RECONNECT_WAIT),
                    });
                }
                Some(FeedEvent::State(_)) => {}
                None => {
                    let why = self.lost.take().map_or_else(
                        || "the feed closed".to_owned(),
                        |lost| format!("disconnected ({})", lost.reason),
                    );
                    return Err(Failure(
                        Outcome::Infrastructure,
                        format!("{}: {why}", self.what),
                    ));
                }
            }
        }
    }
}

/// Parse `--input`: inline JSON, or `@path`.
fn parse_input(input: Option<&str>) -> Result<Value> {
    let Some(input) = input else {
        return Ok(Value::Null);
    };
    let text = match input.strip_prefix('@') {
        Some(path) => std::fs::read_to_string(path)
            .map_err(|error| usage(format!("--input: cannot read {path}: {error}")))?,
        None => input.to_owned(),
    };
    serde_json::from_str(&text).map_err(|error| usage(format!("--input is not JSON: {error}")))
}

/// Parse a task id written `t<N>` or `<N>`.
fn parse_task(text: &str) -> Option<TaskId> {
    text.strip_prefix('t')
        .unwrap_or(text)
        .parse()
        .ok()
        .map(TaskId)
}

/// Parse a signal target: a task id `t<N>` or a step key.
fn parse_target(text: &str) -> TaskTarget {
    text.strip_prefix('t')
        .and_then(|n| n.parse().ok())
        .map_or_else(
            || TaskTarget::Step(StepKey::new(text)),
            |n| TaskTarget::Task(TaskId(n)),
        )
}

fn write_json(
    out: &mut (dyn Write + Send),
    value: &impl serde::Serialize,
    pretty: bool,
) -> Result<()> {
    let text = if pretty {
        serde_json::to_string_pretty(value)
    } else {
        serde_json::to_string(value)
    }
    .map_err(|error| Failure(Outcome::Infrastructure, error.to_string()))?;
    writeln!(out, "{text}").map_err(|error| Failure(Outcome::Infrastructure, error.to_string()))
}

fn line(out: &mut (dyn Write + Send), text: &str) -> Result<()> {
    writeln!(out, "{text}").map_err(|error| Failure(Outcome::Infrastructure, error.to_string()))
}

fn print_snapshot(out: &mut (dyn Write + Send), snapshot: &RunSnapshot) -> Result<()> {
    let summary = &snapshot.summary;
    line(
        out,
        &format!(
            "run {}  {}  {}",
            summary.run_id,
            summary.definition,
            summary.status.as_str()
        ),
    )?;
    if !summary.pre_approved_tools.is_empty() {
        line(
            out,
            &format!(
                "  pre-approved for its agents: {}",
                summary.pre_approved_tools.join(", ")
            ),
        )?;
    }
    for node in &snapshot.graph.nodes {
        line(
            out,
            &format!("  {:<12} {}", node.status.as_str(), node.step_key),
        )?;
    }
    for gate in &snapshot.gates {
        line(
            out,
            &format!(
                "  gate {} on {}",
                gate.key,
                gate.step_key.as_ref().map_or_else(
                    || bcode_workflow_ui::models::task_label(gate.task),
                    ToString::to_string
                )
            ),
        )?;
    }
    for (task, wait) in snapshot.blocked_tasks() {
        line(
            out,
            &format!(
                "  blocked {} {} (run `bcode inbox`)",
                task.record.step_key.as_ref().map_or_else(
                    || bcode_workflow_ui::models::task_label(task.record.id),
                    ToString::to_string
                ),
                wait.needs()
            ),
        )?;
    }
    if let Some(error) = &snapshot.error {
        line(out, &format!("  error {}: {}", error.code, error.message))?;
    }
    Ok(())
}

/// Report steps that became blocked on a person (with the exact commands that resolve what
/// they wait on, read through `host`) and steps that no longer are, to `err`.
async fn report_blocked(
    host: &dyn WorkflowUiHost,
    blocked: &mut BlockedSteps,
    snapshot: &RunSnapshot,
    err: &mut (dyn Write + Send),
) -> Result<()> {
    for change in blocked.update(snapshot) {
        match change {
            BlockedChange::Blocked {
                step,
                wait,
                session,
                ..
            } => {
                let requests = match session {
                    Some(session) => host.person_requests(session).await.unwrap_or_default(),
                    None => Vec::new(),
                };
                for text in blocked_lines(&step, wait, &requests) {
                    line(err, &text)?;
                }
            }
            BlockedChange::Unblocked { step, .. } => line(err, &unblocked_line(&step))?,
        }
    }
    Ok(())
}

/// Follow `run` until it ends: print node status changes to `err` (unless `quiet`), and the
/// final state to `out`. A step blocked on a person is reported with the commands that
/// resolve it, and again when it continues.
async fn follow(
    host: &dyn WorkflowUiHost,
    run: RunId,
    output: Output,
    quiet: bool,
    stream_json: bool,
    out: &mut (dyn Write + Send),
    err: &mut (dyn Write + Send),
) -> Result<Outcome> {
    let mut followed = Followed {
        feed: host
            .subscribe_run(run.clone())
            .map_err(|error| host_failure("watch", &error))?,
        what: format!("run {run}"),
        lost: None,
    };
    let mut seen: BTreeMap<StepKey, NodeStatus> = BTreeMap::new();
    let mut blocked = BlockedSteps::default();
    loop {
        let snapshot = followed.next(quiet, err).await?;
        if stream_json {
            write_json(out, &snapshot, false)?;
        } else if !quiet {
            for node in &snapshot.graph.nodes {
                if seen.insert(node.step_key.clone(), node.status) != Some(node.status) {
                    line(err, &format!("{} {}", node.step_key, node.status.as_str()))?;
                }
            }
            report_blocked(host, &mut blocked, &snapshot, err).await?;
        }
        if let Some(outcome) = run_outcome(snapshot.summary.status) {
            if !stream_json {
                if output.json {
                    write_json(out, &snapshot, true)?;
                } else {
                    print_snapshot(out, &snapshot)?;
                }
            }
            return Ok(outcome);
        }
    }
}

const fn health_label(health: &TriggerHealth) -> &'static str {
    match health {
        TriggerHealth::Pending => "pending",
        TriggerHealth::Running => "running",
        TriggerHealth::Standby { .. } => "standby",
        TriggerHealth::Backoff { .. } => "backoff",
        TriggerHealth::Failed { .. } => "failed",
        TriggerHealth::Finished => "finished",
    }
}

/// Emit a named event and report the runs it reached. Fails when bindings listen to the event
/// and every one of them refused it.
async fn emit_signal(
    host: &dyn WorkflowCliHost,
    name: String,
    event_id: Option<String>,
    payload: Value,
    out: &mut (dyn Write + Send),
) -> Result<Outcome> {
    let emitted = host
        .emit_signal(name, event_id, payload)
        .await
        .map_err(|error| host_failure("signal", &error))?;
    line(out, &format!("event {}", emitted.event_id))?;
    for binding in &emitted.emitted {
        let what = match &binding.outcome {
            TriggerEventOutcome::Admitted { run_id } => format!("started {run_id}"),
            TriggerEventOutcome::Existing { run_id } => format!("already started {run_id}"),
            TriggerEventOutcome::Rejected { reason } => format!("rejected: {reason}"),
        };
        line(out, &format!("{} {what}", binding.binding))?;
    }
    let refused = !emitted.emitted.is_empty()
        && emitted
            .emitted
            .iter()
            .all(|binding| matches!(binding.outcome, TriggerEventOutcome::Rejected { .. }));
    if refused {
        return Err(usage("every trigger bound to the event refused it"));
    }
    Ok(Outcome::Completed)
}

/// Deliver a signal to a run's waiting step or task.
async fn deliver_signal(
    host: &dyn WorkflowCliHost,
    run: String,
    target: &str,
    signal: &str,
    value: Value,
    out: &mut (dyn Write + Send),
) -> Result<Outcome> {
    let task = parse_target(target);
    let key = match (signal.split_once('/'), &task) {
        (Some((name, key)), _) => SignalKey::new(name, key),
        (None, TaskTarget::Step(step)) => SignalKey::new(signal, step.as_str()),
        (None, TaskTarget::Task(_)) => {
            return Err(usage("a task target needs the signal as name/key"));
        }
    };
    let delivery = host
        .signal(
            SignalTarget {
                run: RunId::from(run),
                task,
                key,
            },
            value,
        )
        .await
        .map_err(|error| host_failure("signal", &error))?;
    match delivery {
        SignalDelivery::Delivered => {
            line(out, "delivered")?;
            Ok(Outcome::Completed)
        }
        SignalDelivery::Duplicate => {
            line(out, "duplicate: delivered before")?;
            Ok(Outcome::Completed)
        }
        SignalDelivery::Closed => Err(usage("the gate has closed")),
        SignalDelivery::NotFound => Err(usage("no task waits for that signal")),
        SignalDelivery::Invalid => Err(usage("the value does not match the gate")),
    }
}

/// Run `command` (the UI when `None`) against `host`, writing results to `out` and progress
/// and errors to `err`; returns the outcome (the exit code).
///
/// # Panics
///
/// * When the interactive UI is opened on a current-thread Tokio runtime.
pub async fn execute(
    command: Option<WorkflowsCommand>,
    host: Arc<dyn WorkflowCliHost>,
    out: &mut (dyn Write + Send),
    err: &mut (dyn Write + Send),
) -> Outcome {
    match Box::pin(command_outcome(
        command.unwrap_or(WorkflowsCommand::Ui { target: None }),
        host,
        out,
        err,
    ))
    .await
    {
        Ok(outcome) => outcome,
        Err(Failure(outcome, message)) => {
            let _ = writeln!(err, "workflows: {message}");
            outcome
        }
    }
}

#[allow(clippy::too_many_lines)] // one arm per command reads as the command table
async fn command_outcome(
    command: WorkflowsCommand,
    host: Arc<dyn WorkflowCliHost>,
    out: &mut (dyn Write + Send),
    err: &mut (dyn Write + Send),
) -> Result<Outcome> {
    match command {
        WorkflowsCommand::Ui { target } => {
            let handoff = host.take_handoff();
            let ui_host: Arc<dyn WorkflowUiHost> = host;
            Box::pin(bcode_workflow_ui::run(RunOptions {
                host: ui_host,
                ui: UiOptions::default(),
                target,
                handoff,
            }))
            .await
            .map_err(|error| Failure(Outcome::Infrastructure, error.to_string()))?;
            Ok(Outcome::Completed)
        }
        WorkflowsCommand::List { output } => {
            let mut feed = host
                .subscribe_catalog()
                .map_err(|error| host_failure("list", &error))?;
            let catalog = next_snapshot(&mut feed, "catalog").await?;
            if output.json {
                write_json(out, &catalog, true)?;
            } else {
                for entry in catalog.entries() {
                    line(
                        out,
                        &format!(
                            "{:<9} {:<15} {}",
                            entry.readiness.as_str(),
                            catalog.source_of(entry),
                            entry.name
                        ),
                    )?;
                }
            }
            Ok(Outcome::Completed)
        }
        WorkflowsCommand::Run {
            name,
            input,
            wait,
            headless,
            pre_approve,
            pre_approve_listed,
            output,
        } => {
            let input = parse_input(input.as_deref())?;
            let pre_approved_tools = choose_pre_approvals(
                host.as_ref(),
                &name,
                &pre_approve,
                pre_approve_listed,
                headless,
                err,
            )
            .await?;
            let run = host
                .start_run(StartRun {
                    definition: name,
                    input,
                    pre_approved_tools,
                })
                .await
                .map_err(|error| host_failure("run", &error))?;
            if !wait {
                if output.json {
                    write_json(out, &serde_json::json!({ "run_id": run }), false)?;
                } else {
                    line(out, run.as_str())?;
                }
                return Ok(Outcome::Completed);
            }
            if !headless {
                line(err, &format!("run {run} started"))?;
            }
            follow(host.as_ref(), run, output, headless, false, out, err).await
        }
        WorkflowsCommand::Inspect { run, output } => {
            let mut feed = host
                .subscribe_run(RunId::from(run.clone()))
                .map_err(|error| host_failure("inspect", &error))?;
            let snapshot = next_snapshot(&mut feed, &format!("run {run}")).await?;
            if output.json {
                write_json(out, &snapshot, true)?;
            } else {
                print_snapshot(out, &snapshot)?;
            }
            Ok(Outcome::Completed)
        }
        WorkflowsCommand::Watch { run, output } => {
            follow(
                host.as_ref(),
                RunId::from(run),
                output,
                output.json,
                output.json,
                out,
                err,
            )
            .await
        }
        WorkflowsCommand::Signal {
            name,
            target,
            signal,
            json,
            event_id,
        } => {
            let value: Value = match json {
                Some(json) => serde_json::from_str(&json)
                    .map_err(|error| usage(format!("--json is not JSON: {error}")))?,
                None => Value::Null,
            };
            match (target, signal) {
                (None, None) => emit_signal(host.as_ref(), name, event_id, value, out).await,
                (Some(target), Some(signal)) => {
                    if event_id.is_some() {
                        return Err(usage("--event-id applies to named events only"));
                    }
                    deliver_signal(host.as_ref(), name, &target, &signal, value, out).await
                }
                _ => Err(usage(
                    "give a signal name alone, or a run, a target and a signal",
                )),
            }
        }
        WorkflowsCommand::Triggers { output } => {
            let bindings = host
                .trigger_status()
                .await
                .map_err(|error| host_failure("triggers", &error))?;
            if output.json {
                write_json(out, &bindings, true)?;
            } else {
                for binding in &bindings {
                    line(
                        out,
                        &format!("{:<10} {}", health_label(&binding.health), binding.binding),
                    )?;
                    if let TriggerHealth::Backoff { error, .. } | TriggerHealth::Failed { error } =
                        &binding.health
                    {
                        line(out, &format!("{:<10} {error}", ""))?;
                    }
                    if let Some(event) = &binding.last_event
                        && let TriggerEventOutcome::Rejected { reason } = &event.outcome
                    {
                        line(
                            out,
                            &format!("{:<10} dropped event {}: {reason}", "", event.event_id),
                        )?;
                    }
                }
            }
            Ok(Outcome::Completed)
        }
        WorkflowsCommand::Abort { run, task, reason } => {
            let run = RunId::from(run);
            let target = match task {
                Some(task) => AbortTarget::Task {
                    run,
                    task: parse_task(&task)
                        .ok_or_else(|| usage(format!("{task:?} is not a task id")))?,
                },
                None => AbortTarget::Run { run },
            };
            host.abort(target, reason)
                .await
                .map_err(|error| host_failure("abort", &error))?;
            line(out, "abort requested")?;
            Ok(Outcome::Completed)
        }
        WorkflowsCommand::Validate { path, output } => {
            let diagnostics = host
                .validate(path.clone())
                .await
                .map_err(|error| host_failure("validate", &error))?;
            if output.json {
                write_json(out, &diagnostics, true)?;
            } else if diagnostics.is_empty() {
                line(out, &format!("{}: valid", path.display()))?;
            } else {
                for diagnostic in &diagnostics {
                    let place = diagnostic
                        .place()
                        .map_or_else(String::new, |place| format!("{place}: "));
                    line(
                        out,
                        &format!(
                            "{}: {} [{}] {place}{}",
                            path.display(),
                            diagnostic.severity.as_str(),
                            diagnostic.code,
                            diagnostic.message
                        ),
                    )?;
                }
            }
            if has_errors(&diagnostics) {
                Ok(Outcome::Usage)
            } else {
                Ok(Outcome::Completed)
            }
        }
    }
}

#[cfg(test)]
mod tests;
