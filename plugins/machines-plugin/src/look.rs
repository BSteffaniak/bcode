//! What is on a machine: what it is short of, its checkouts, and what its agents do.
//!
//! All of it comes from one script, so that a machine is reached once. What agents do is told by the
//! Bcode there. No file of a harness is read.
use crate::{
    claude::write_private,
    providers::Provider,
    record,
    setup::{self, login},
    work::{self, Doing},
};
use bcode_machine_models::{
    AgentAsk, AgentAskKind, AgentState, AgentStatus, CheckoutStatus, MACHINE_STATUS_VERSION,
    Machine, MachineLook, MachineResources, PullRequestStatus,
};
use bcode_session_models::{
    SESSION_STATUS_VERSION, SessionActivityState, SessionAskKind, SessionGlanceOutcome,
    SessionStatus, SessionSummary, current_unix_timestamp_ms,
};
use std::{path::PathBuf, time::Duration};

/// How long a machine may take. One that needs longer is as good as unreachable for whoever waits.
pub const LIMIT: Duration = Duration::from_secs(30);

/// An agent that works and gives no sign of it for so long is told as silent, in milliseconds. A
/// build may well take some minutes.
pub const SILENT_AFTER: u64 = 15 * 60 * 1000;

/// The script, which defines `look`.
const SCRIPT: &str = concat!(include_str!("checkouts.sh"), include_str!("look.sh"));

/// What to look at.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum At {
    Everything,
    /// Only the agents, which is quicker.
    Agents,
}

fn script(at: At) -> String {
    let only = if at == At::Agents { "1" } else { "" };
    format!(
        "agents_only={only}\nearlier_sessions() {{\n{}\n}}\n{SCRIPT}\nlook",
        work::list_sessions()
    )
}

/// Look at a running machine.
pub async fn look(
    provider: &Provider<'_>,
    machine: &Machine,
    at: At,
    limit: Duration,
) -> Result<MachineLook, String> {
    let command = login(&script(at));
    let answer = setup::remote(provider, machine, &command, &[]);
    let output = tokio::time::timeout(limit, answer)
        .await
        .unwrap_or_else(|_| Err(format!("did not answer within {} seconds", limit.as_secs())))?;
    Ok(read(&output))
}

fn numbers(text: &str) -> impl Iterator<Item = Option<u64>> {
    text.split_whitespace().map(|word| word.parse().ok())
}

/// What the script printed. A login shell may have printed more.
fn read(output: &str) -> MachineLook {
    let mut look = MachineLook {
        version: MACHINE_STATUS_VERSION,
        observed_at_ms: current_unix_timestamp_ms(),
        resources: MachineResources::default(),
        checkouts: Vec::new(),
        agents: Vec::new(),
        agents_unknown: false,
        problems: Vec::new(),
    };
    let mut told = false;
    for line in output.lines() {
        let Some(line) = line.strip_prefix("--- ") else {
            told = told || read_agents(line, &mut look);
            continue;
        };
        let (what, rest) = line.split_once(' ').unwrap_or((line, ""));
        let mut first = numbers(rest);
        let mut next = || first.next().flatten();
        let resources = &mut look.resources;
        match what {
            "disk" => {
                resources.disk_total_bytes = next().map(|size| size * 1024);
                resources.disk_free_bytes = next().map(|size| size * 1024);
            }
            "memory" => {
                resources.memory_total_bytes = next().map(|size| size * 1024);
                resources.memory_free_bytes = next().map(|size| size * 1024);
            }
            "load" => resources.load_hundredths = hundredths(rest.trim()),
            "processors" => {
                resources.processors = next().and_then(|count| u32::try_from(count).ok());
            }
            "checkout" => look.checkouts.extend(checkout(rest)),
            "nothing" => {
                told = true;
                look.problems.push("there is no Bcode on it".to_owned());
            }
            "earlier" => {
                told = true;
                look.agents = earlier(output);
                look.problems.push(format!(
                    "its Bcode{} cannot tell how agents ended or what they said; a newer one can",
                    if rest.is_empty() {
                        String::new()
                    } else {
                        format!(" ({rest})")
                    }
                ));
            }
            "silent" => {
                look.agents_unknown = true;
                look.problems
                    .push("its Bcode does not tell of its sessions".to_owned());
            }
            _ => {}
        }
    }
    if !told {
        look.agents_unknown = true;
        look.problems
            .push("its Bcode gave an answer that this one does not understand".to_owned());
    }
    look.agents
        .sort_by_key(|agent| std::cmp::Reverse(agent.last_activity_ms));
    look
}

/// A number such as `2.05`, times a hundred.
fn hundredths(text: &str) -> Option<u64> {
    let (whole, part) = text.split_once(['.', ',']).unwrap_or((text, ""));
    let part: String = part.chars().chain("00".chars()).take(2).collect();
    Some(whole.parse::<u64>().ok()? * 100 + part.parse::<u64>().ok()?)
}

fn checkout(text: &str) -> Option<CheckoutStatus> {
    let mut parts = text.split('\t');
    let mut counts = numbers(parts.next()?);
    let mut count = || counts.next().flatten();
    let (uncommitted_files, unpushed_commits, stashes) = (count()?, count()?, count()?);
    let directory = parts.next()?.to_owned();
    let branch = parts.next().unwrap_or_default();
    let pull_request = parts.next().and_then(|text| {
        let (number, url) = text.split_once(' ')?;
        Some(PullRequestStatus {
            number: number.parse().ok()?,
            url: url.to_owned(),
        })
    });
    Some(CheckoutStatus {
        directory,
        branch: (!branch.is_empty()).then(|| branch.to_owned()),
        uncommitted_files,
        unpushed_commits,
        stashes,
        pull_request,
    })
}

/// Read a report of `bcode session status`. Returns whether the line is one.
///
/// The Bcode there may be newer than this one. A session that this one does not understand is told as
/// such and hides none of the others.
fn read_agents(line: &str, look: &mut MachineLook) -> bool {
    let Ok(serde_json::Value::Object(mut report)) = serde_json::from_str(line) else {
        return false;
    };
    let (Some(version), Some(serde_json::Value::Array(sessions))) =
        (report.get("version").cloned(), report.remove("sessions"))
    else {
        return false;
    };
    if version != SESSION_STATUS_VERSION {
        return false;
    }
    let observed_at_ms = report
        .get("observed_at_ms")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(look.observed_at_ms);
    for session in sessions {
        match understood(session) {
            Some(session) => look.agents.push(agent(session, observed_at_ms)),
            None => look
                .problems
                .push("this Bcode is too old to understand one of its sessions".to_owned()),
        }
    }
    if let Some(issues) = report.get("issues").and_then(serde_json::Value::as_array) {
        let issues = issues.iter().filter_map(serde_json::Value::as_str);
        look.problems.extend(issues.map(str::to_owned));
    }
    true
}

/// A session, without what a later version may say of its state.
fn understood(session: serde_json::Value) -> Option<SessionStatus> {
    if let Ok(session) = serde_json::from_value(session.clone()) {
        return Some(session);
    }
    let mut session = session;
    let glance = session.get_mut("glance")?;
    if let Some(states) = glance
        .pointer_mut("/activity/states")
        .and_then(serde_json::Value::as_array_mut)
    {
        states
            .retain(|state| serde_json::from_value::<SessionActivityState>(state.clone()).is_ok());
        if states.is_empty() {
            states.push(serde_json::json!("unknown"));
        }
    }
    if let Some(outcome) = glance.pointer_mut("/work/outcome")
        && serde_json::from_value::<SessionGlanceOutcome>(outcome.clone()).is_err()
    {
        *outcome = serde_json::Value::Null;
    }
    serde_json::from_value(session).ok()
}

fn agent(session: SessionStatus, observed_at_ms: u64) -> AgentStatus {
    let glance = session.glance;
    let last_activity_ms = (glance.work.last_activity_ms).unwrap_or(glance.updated_at_ms);
    let asks: Vec<_> = (session.asks.into_iter())
        .map(|ask| AgentAsk {
            id: ask.id,
            kind: match ask.kind {
                SessionAskKind::Permission => AgentAskKind::Permission,
                SessionAskKind::Question => AgentAskKind::Question,
            },
            text: ask.text,
        })
        .collect();
    let states = &glance.activity.states;
    let state = state(
        states,
        glance.work.outcome,
        asks,
        last_activity_ms,
        observed_at_ms,
    );
    AgentStatus {
        session_id: glance.session_id,
        parent_id: glance.parent_id,
        title: glance.title,
        directory: (session.working_directory)
            .map(|directory| directory.to_string_lossy().into_owned()),
        state,
        last_activity_ms,
        last_text: glance.work.last_text,
        harness: glance.work.harness,
        model: (glance.model).map(|model| model.display_name.unwrap_or(model.model_id)),
        queued_messages: (glance.activity.evidence).map_or(0, |evidence| evidence.queued),
    }
}

fn state(
    states: &[SessionActivityState],
    outcome: Option<SessionGlanceOutcome>,
    asks: Vec<AgentAsk>,
    last_activity_ms: u64,
    observed_at_ms: u64,
) -> AgentState {
    use SessionActivityState as Activity;
    let has = |wanted: Activity| states.contains(&wanted);
    if !asks.is_empty() || has(Activity::PermissionWait) || has(Activity::InputWait) {
        return AgentState::NeedsAnswer { asks };
    }
    if let Some(SessionGlanceOutcome::UsageLimit { reason, until_ms }) = outcome {
        return AgentState::UsageLimit { reason, until_ms };
    }
    if has(Activity::Running) || has(Activity::Queued) {
        return if observed_at_ms.saturating_sub(last_activity_ms) > SILENT_AFTER {
            AgentState::Silent {
                since_ms: last_activity_ms,
            }
        } else {
            AgentState::Working
        };
    }
    match outcome {
        Some(SessionGlanceOutcome::Completed) => AgentState::Finished,
        Some(SessionGlanceOutcome::Interrupted) => AgentState::Interrupted,
        Some(SessionGlanceOutcome::Failed { reason }) => AgentState::Failed { reason },
        // It may run where that Bcode cannot see it.
        _ if has(Activity::Unknown) => AgentState::Unknown,
        Some(SessionGlanceOutcome::Unfinished) => AgentState::Failed {
            reason: Some("its last turn was cut off before it ended".to_owned()),
        },
        _ if has(Activity::Failed) => AgentState::Failed { reason: None },
        _ if has(Activity::Interrupted) => AgentState::Interrupted,
        _ if has(Activity::Settled) => AgentState::Finished,
        _ => AgentState::Idle,
    }
}

/// What a Bcode without `session status` tells.
fn earlier(output: &str) -> Vec<AgentStatus> {
    let doing = work::doing(output);
    let mut sessions: Vec<_> = output
        .lines()
        .filter_map(|line| serde_json::from_str::<SessionSummary>(line).ok())
        .filter(|session| session.is_picker_visible() && session.parent_id.is_none())
        .collect();
    sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at_ms));
    // It was asked only about these.
    sessions.truncate(20);
    sessions
        .into_iter()
        .map(|session| AgentStatus {
            session_id: session.id,
            parent_id: None,
            title: session.title().map(str::to_owned),
            directory: Some(session.working_directory.to_string_lossy().into_owned()),
            state: match doing.get(&session.id) {
                Some(Doing::Working) => AgentState::Working,
                Some(Doing::Waiting) => AgentState::NeedsAnswer { asks: Vec::new() },
                None => AgentState::Unknown,
            },
            last_activity_ms: session.updated_at_ms,
            last_text: None,
            harness: None,
            model: None,
            queued_messages: 0,
        })
        .collect()
}

fn file(provider: &str, id: &str) -> PathBuf {
    record::file_in(&record::directory().join("looks"), provider, id)
}

/// Keep a look for when the machine cannot be reached. It only helps, so failing is no failure.
pub fn keep(provider: &Provider<'_>, machine: &Machine, look: &MachineLook) {
    if let Ok(text) = serde_json::to_string(look) {
        let _ = write_private(&file(&provider.info.provider_id, &machine.id), &text);
    }
}

/// The last look at a machine from this computer.
pub fn kept(provider: &Provider<'_>, machine: &Machine) -> Option<MachineLook> {
    let text = std::fs::read(file(&provider.info.provider_id, &machine.id)).ok()?;
    serde_json::from_slice(&text)
        .ok()
        .filter(|look: &MachineLook| look.version == MACHINE_STATUS_VERSION)
}

/// Drop what was kept of a machine that is gone.
pub fn forget(provider: &str, id: &str) {
    let _ = std::fs::remove_file(file(provider, id));
}

#[cfg(test)]
#[path = "look_tests.rs"]
mod tests;
