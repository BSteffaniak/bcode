//! The sessions on machines, as the last look at each machine from this computer found them.
//!
//! Bcode's session list shows them. Only what is kept here is read: no provider is asked and no
//! machine is reached, so that listing neither waits for a machine nor wakes one.

use crate::{
    look,
    placement::repository,
    record::{self, Known, Record},
};
use bcode_machine_models::{AgentState, AgentStatus, MachineLook};
use bcode_session_elsewhere::{
    ElsewhereSession, ElsewhereSessionState, ListElsewhereSessionsRequest,
    ListElsewhereSessionsResponse,
};
use std::{cmp::Reverse, path::Path};

pub fn list(request: &ListElsewhereSessionsRequest) -> ListElsewhereSessionsResponse {
    let machines: Vec<_> = record::all_still_there()
        .into_iter()
        .filter_map(|(known, record)| Some((look::kept_of(&known)?, known, record)))
        .collect();
    // Without a machine there is nothing to compare the project with.
    let here = (request.working_directory.as_deref())
        .filter(|_| !machines.is_empty())
        .and_then(|directory| crate::cli::origin_in(Path::new(directory)))
        .and_then(|origin| repository(&origin));
    let mut sessions: Vec<_> = machines
        .into_iter()
        .flat_map(|(look, known, record)| of_machine(look, &known, &record, here.as_deref()))
        .collect();
    sessions.sort_by_key(|session| Reverse(session.last_activity_ms));
    sessions.truncate(usize::try_from(request.limit).unwrap_or(usize::MAX));
    ListElsewhereSessionsResponse { sessions }
}

fn of_machine(
    look: MachineLook,
    known: &Known,
    record: &Record,
    here: Option<&str>,
) -> Vec<ElsewhereSession> {
    let Some(name) = record.its_name() else {
        return Vec::new();
    };
    let project = record.origin.as_deref().and_then(repository);
    let is_here = project.is_some() && project.as_deref() == here;
    // The provider tells apart machines of the same name.
    let machine = format!("{}/{name}", known.provider);
    let seen_at_ms = look.observed_at_ms;
    look.agents
        .into_iter()
        .map(|agent| ElsewhereSession {
            place_id: format!("{}-{}", known.provider, known.id),
            place: name.to_owned(),
            open: vec![
                "machine".to_owned(),
                "open".to_owned(),
                machine.clone(),
                format!("--session={}", agent.session_id),
            ],
            state: state(&agent),
            session_id: agent.session_id.to_string(),
            parent_id: agent.parent_id.map(|parent| parent.to_string()),
            title: agent.title,
            agent: agent.harness,
            model: agent.model,
            directory: agent.directory,
            // Whoever knows the project does not need the host it is kept at.
            project: (project.as_deref())
                .map(|project| project.split_once('/').map_or(project, |(_, path)| path))
                .map(str::to_owned),
            here: is_here,
            last_activity_ms: agent.last_activity_ms,
            seen_at_ms,
        })
        .collect()
}

const fn state(agent: &AgentStatus) -> ElsewhereSessionState {
    match &agent.state {
        AgentState::Working
        | AgentState::Silent { .. }
        | AgentState::UsageLimit { goes_on: true, .. } => ElsewhereSessionState::Works,
        AgentState::NeedsAnswer { .. } => ElsewhereSessionState::Waits,
        AgentState::Unknown => ElsewhereSessionState::Unknown,
        AgentState::Failed { .. }
        | AgentState::UsageLimit { .. }
        | AgentState::Interrupted
        | AgentState::Finished
        | AgentState::Ended
        | AgentState::Idle => ElsewhereSessionState::Idle,
    }
}

#[cfg(test)]
#[path = "known_sessions_tests.rs"]
mod tests;
