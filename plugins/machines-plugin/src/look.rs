//! What is on a machine: what it is short of, its checkouts, and what its agents do.
//!
//! All of it comes from one script, so that a machine is reached once. What agents do is told by the
//! Bcode there. No file of a harness is read.
use crate::{
    claude::write_private,
    providers::Provider,
    record,
    setup::{login, remote_within},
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

/// The script, which defines `look`. It needs [`crate::again::marks`].
pub const SCRIPT: &str = concat!(
    include_str!("checkouts.sh"),
    include_str!("used.sh"),
    include_str!("look.sh")
);

/// What to look at.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum At {
    Everything,
    /// Everything but the checkouts, which take longest.
    #[cfg(feature = "tui")]
    AllButCheckouts,
    /// Only the agents, which is quicker.
    Agents,
}

pub fn script(at: At) -> String {
    let (only, without) = match at {
        At::Everything => ("", ""),
        #[cfg(feature = "tui")]
        At::AllButCheckouts => ("", "1"),
        At::Agents => ("1", ""),
    };
    format!(
        "agents_only={only}\nno_checkouts={without}\nearlier_sessions() {{\n{}\n}}\n{}\n{SCRIPT}\nlook",
        work::list_sessions(),
        crate::again::marks()
    )
}

/// Look at a running machine. What it did not tell in time is missing in the look, which says so.
///
/// # Errors
/// Fails when it told nothing.
pub async fn look(
    provider: &Provider<'_>,
    machine: &Machine,
    at: At,
    limit: Duration,
) -> Result<MachineLook, String> {
    let command = login(&script(at));
    let answer = remote_within(provider, machine, &command, limit).await;
    provider.leave(&machine.id);
    let (output, cut) = answer?;
    provider.note_use(&machine.id, &output);
    read(&output, at, cut)
}

fn numbers(text: &str) -> impl Iterator<Item = Option<u64>> {
    text.split_whitespace().map(|word| word.parse().ok())
}

/// What the script printed. A login shell may have printed more. `cut` says why it did not come to its
/// end, which is an error when it told nothing yet.
pub fn read(output: &str, at: At, cut: Option<String>) -> Result<MachineLook, String> {
    let mut look = MachineLook {
        version: MACHINE_STATUS_VERSION,
        observed_at_ms: current_unix_timestamp_ms(),
        resources: MachineResources::default(),
        checkouts: Vec::new(),
        checkouts_unknown: false,
        agents: Vec::new(),
        agents_unknown: false,
        commands: Vec::new(),
        running_layers: Vec::new(),
        problems: Vec::new(),
    };
    // Whether its agents were told of, and whether the script came to its end.
    let (mut told, mut whole) = (false, false);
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
            "layer" if !rest.is_empty() => look.running_layers.push(rest.to_owned()),
            "command" => look.commands.extend(next()),
            "checkout" => match checkout(rest) {
                Some(checkout) => look.checkouts.push(checkout),
                None => look.checkouts_unknown = true,
            },
            "more" => {
                look.checkouts_unknown = true;
                look.problems
                    .push("there are more checkouts than it could look at in time".to_owned());
            }
            "request" => pull_request(rest, &mut look.checkouts),
            "end" => whole = true,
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
            "slow" => {
                told = true;
                look.agents_unknown = true;
                look.problems
                    .push("its Bcode did not tell of its sessions in time".to_owned());
            }
            "silent" => {
                told = true;
                look.agents_unknown = true;
                look.problems
                    .push("its Bcode does not tell of its sessions".to_owned());
            }
            _ => {}
        }
    }
    if !whole {
        let cut = cut.unwrap_or_else(|| "it stopped before the end".to_owned());
        if !told {
            return Err(cut);
        }
        look.checkouts_unknown = at == At::Everything;
        look.problems.push(format!("not all is known: {cut}"));
    } else if !told {
        look.agents_unknown = true;
        look.problems
            .push("its Bcode gave an answer that this one does not understand".to_owned());
    }
    look.agents
        .sort_by_key(|agent| std::cmp::Reverse(agent.last_activity_ms));
    Ok(look)
}

/// A number such as `2.05`, times a hundred.
fn hundredths(text: &str) -> Option<u64> {
    let (whole, part) = text.split_once(['.', ',']).unwrap_or((text, ""));
    let part: String = part.chars().chain("00".chars()).take(2).collect();
    Some(whole.parse::<u64>().ok()? * 100 + part.parse::<u64>().ok()?)
}

pub fn checkout(text: &str) -> Option<CheckoutStatus> {
    let mut parts = text.split('\t');
    let counts = parts.next()?;
    // A "!" marks what Git did not tell to its end.
    let unread = counts.contains('!');
    let counts = counts.replace('!', "");
    let mut counts = numbers(&counts);
    let mut count = || counts.next().flatten();
    let (uncommitted_files, unpushed_commits, stashes) = (count()?, count()?, count()?);
    let directory = parts.next()?.to_owned();
    let branch = parts.next().unwrap_or_default();
    Some(CheckoutStatus {
        directory,
        branch: (!branch.is_empty()).then(|| branch.to_owned()),
        unread,
        uncommitted_files,
        unpushed_commits,
        stashes,
        pull_request: None,
    })
}

/// Note a pull request with the checkout whose branch it is for: "NUMBER URL<tab>DIRECTORY".
fn pull_request(text: &str, checkouts: &mut [CheckoutStatus]) {
    if let Some((request, directory)) = text.split_once('\t')
        && let Some((number, url)) = request.split_once(' ')
        && let Ok(number) = number.parse()
        && let Some(checkout) = checkouts.iter_mut().find(|one| one.directory == directory)
    {
        checkout.pull_request = Some(PullRequestStatus {
            number,
            url: url.to_owned(),
        });
    }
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
        if let Some(session) = understood(session) {
            look.agents.push(agent(session, observed_at_ms));
        } else {
            look.agents_unknown = true;
            look.problems
                .push("this Bcode is too old to understand one of its sessions".to_owned());
        }
    }
    if let Some(issues) = report.get("issues").and_then(serde_json::Value::as_array) {
        look.agents_unknown |= !issues.is_empty();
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
    let mut state = state(
        states,
        glance.work.outcome,
        asks,
        last_activity_ms,
        observed_at_ms,
    );
    if matches!(state, AgentState::Working | AgentState::Silent { .. })
        && states.contains(&SessionActivityState::Running)
        && let Some(wait) = glance.work.tool_wait
    {
        state = AgentState::Silent {
            since_ms: wait.since_ms,
            tool: Some(wait.tool),
        };
    }
    AgentStatus {
        session_id: glance.session_id,
        parent_id: glance.parent_id,
        title: glance.title,
        directory: (session.working_directory)
            .map(|directory| directory.to_string_lossy().into_owned()),
        state,
        created_at_ms: session.created_at_ms,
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
    let limited = (outcome.as_ref())
        .is_some_and(|it| it.is_at_usage_limit(has(Activity::Running), observed_at_ms));
    match outcome {
        Some(SessionGlanceOutcome::UsageLimit {
            reason,
            until_ms,
            goes_on,
        }) if limited => {
            return AgentState::UsageLimit {
                reason,
                until_ms,
                goes_on,
            };
        }
        _ => {}
    }
    if has(Activity::Running) || has(Activity::Queued) {
        return if observed_at_ms.saturating_sub(last_activity_ms) > SILENT_AFTER {
            AgentState::Silent {
                since_ms: last_activity_ms,
                tool: None,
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
    let activities = work::activities(output);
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
            state: activities
                .get(&session.id)
                .map_or(AgentState::Unknown, |states| earlier_state(states)),
            created_at_ms: Some(session.created_at_ms),
            last_activity_ms: session.updated_at_ms,
            last_text: None,
            harness: None,
            model: None,
            queued_messages: 0,
        })
        .collect()
}

fn earlier_state(states: &[SessionActivityState]) -> AgentState {
    match work::doing_in(states) {
        Some(Doing::Working) => AgentState::Working,
        Some(Doing::Waiting) => AgentState::NeedsAnswer { asks: Vec::new() },
        Some(Doing::Limited(until)) => work::waits_for_limit(until),
        None if states.contains(&SessionActivityState::Unknown) => AgentState::Unknown,
        None => AgentState::Ended,
    }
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
    read_kept(&provider.info.provider_id, &machine.id)
}

/// The same for a machine that is only known by its record.
pub fn kept_of(known: &record::Known) -> Option<MachineLook> {
    read_kept(&known.provider, &known.id)
}

fn read_kept(provider: &str, id: &str) -> Option<MachineLook> {
    let text = std::fs::read(file(provider, id)).ok()?;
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
