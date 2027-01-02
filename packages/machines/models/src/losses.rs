//! What ending a machine would lose, so that whoever wants to end one is asked with that in sight.

use crate::{AgentState, CheckoutStatus, MachineProviderInfo, MachineState, MachineStatus};
use bcode_session_models::current_unix_timestamp_ms;
use serde::{Deserialize, Serialize};

/// Something that ends a machine or what runs on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ending {
    /// It is turned off.
    Stop,
    /// It is deleted.
    Delete,
    /// It does not answer and is restarted, perhaps from an older copy of its disk.
    Recover,
}

/// What is lost by an [`Ending`]. Nobody is asked about one that loses nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Losses {
    /// The machine is gone with everything on it.
    #[serde(default)]
    pub disk: bool,
    /// The sessions whose agents are interrupted, one line for each.
    #[serde(default)]
    pub sessions: Vec<String>,
    /// The checkouts with work that is nowhere else, one line for each. Only when that work is lost
    /// or somebody may count on it being pushed.
    #[serde(default)]
    pub work: Vec<String>,
    /// Why more may be lost than is told here. Absent when all is known.
    #[serde(default)]
    pub unknown: Option<String>,
    /// What else the provider says is lost, one line for each.
    #[serde(default)]
    pub more: Vec<String>,
}

impl Losses {
    /// What this ending loses of a machine, by the last look at it. `provider` is the description
    /// of its provider.
    #[must_use]
    pub fn of(ending: Ending, status: &MachineStatus, provider: &MachineProviderInfo) -> Self {
        // A computer that the user has anyway is only taken off the list.
        if provider.existing {
            return Self::default();
        }
        // Of one that does not answer, nobody knows whether its programs still run.
        let runs = ending == Ending::Recover
            || matches!(
                status.machine.state,
                MachineState::Running | MachineState::Starting
            );
        if ending == Ending::Stop && !runs {
            return Self::default();
        }
        let look = status.look.as_ref();
        let sessions = look.filter(|_| runs).map_or_else(Vec::new, |look| {
            (look.agents.iter())
                .filter_map(|agent| {
                    let does = match &agent.state {
                        AgentState::Working | AgentState::Silent { .. } => "is still working",
                        AgentState::NeedsAnswer { .. } => "waits for an answer",
                        AgentState::UsageLimit { goes_on: true, .. } => {
                            "waits for a usage limit to end and goes on by itself then"
                        }
                        AgentState::Unknown => "may still be working",
                        _ => return None,
                    };
                    let title = agent.title.as_deref().unwrap_or("without a title");
                    Some(plain(&format!("session \u{201c}{title}\u{201d} {does}")))
                })
                .collect()
        });
        let work = look.map_or_else(Vec::new, |look| {
            let more = look.checkouts_unknown.then(|| {
                "checkouts that nobody looked at, because there are too many or it took too long"
                    .to_owned()
            });
            (look.checkouts.iter().filter_map(unsaved))
                .chain(more)
                .collect()
        });
        let unknown = match (&status.problem, look) {
            (problem, None) if ending == Ending::Delete => {
                let why = problem.as_deref().unwrap_or("nobody looked at it");
                let why = plain(why);
                Some(format!(
                    "perhaps work that was not pushed: nothing is known of it ({why})"
                ))
            }
            (Some(problem), Some(look)) => {
                let minutes =
                    current_unix_timestamp_ms().saturating_sub(look.observed_at_ms) / 60_000;
                let age = match minutes {
                    0..60 => format!("{minutes} minutes"),
                    60..2880 => format!("{} hours", minutes / 60),
                    _ => format!("{} days", minutes / 1440),
                };
                Some(format!("this was seen {age} ago ({})", plain(problem)))
            }
            (Some(problem), None) => Some(format!("nobody could look at it ({})", plain(problem))),
            (None, Some(look)) if runs && look.agents_unknown => {
                Some("it does not tell what all of its agents do".to_owned())
            }
            _ => None,
        };
        Self {
            disk: ending == Ending::Delete || (ending == Ending::Stop && provider.disposable),
            sessions,
            work,
            unknown,
            more: Vec::new(),
        }
    }

    /// The same with what the provider says of it, as in [`crate::MachineAbility::loses`].
    #[must_use]
    pub fn and(mut self, provider_says: Option<&str>) -> Self {
        self.more.extend(provider_says.map(plain));
        self
    }

    /// Whether nothing is lost, so that nobody needs to be asked.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        !self.disk
            && self.sessions.is_empty()
            && self.work.is_empty()
            && self.unknown.is_none()
            && self.more.is_empty()
    }

    /// All of it, for people, one line for each.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let disk = self
            .disk
            .then(|| "its disk with everything on it".to_owned());
        disk.into_iter()
            .chain(self.sessions.iter().cloned())
            .chain(self.work.iter().cloned())
            .chain(self.more.iter().cloned())
            .chain(self.unknown.clone())
            .collect()
    }
}

/// What is only in this checkout, if anything is.
fn unsaved(checkout: &CheckoutStatus) -> Option<String> {
    let found: Vec<_> = [
        (checkout.uncommitted_files, "uncommitted file", "s"),
        (checkout.unpushed_commits, "unpushed commit", "s"),
        (checkout.stashes, "stash", "es"),
    ]
    .into_iter()
    .filter(|(count, ..)| *count > 0)
    .map(|(count, what, several)| {
        let several = if count == 1 { "" } else { several };
        format!("{count} {what}{several}")
    })
    .chain((checkout.unread).then(|| "Git could not tell all that is only there".to_owned()))
    .collect();
    let branch = checkout
        .branch
        .as_ref()
        .map_or_else(String::new, |branch| format!(" on {branch}"));
    (!found.is_empty()).then(|| {
        plain(&format!(
            "~/{}{branch}: {}",
            checkout.directory,
            found.join(", ")
        ))
    })
}

/// Text from a machine must not control the terminal of whoever reads it.
fn plain(text: &str) -> String {
    text.replace(char::is_control, " ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AgentStatus, MACHINE_STATUS_VERSION, Machine, MachineLook, MachineResources};
    use bcode_session_models::SessionId;

    fn provider() -> MachineProviderInfo {
        MachineProviderInfo {
            provider_id: "some".to_owned(),
            display_name: "Some".to_owned(),
            problem: None,
            not_set_up: false,
            existing: false,
            no_copies: false,
            disposable: false,
        }
    }

    fn agent(title: &str, state: AgentState) -> AgentStatus {
        AgentStatus {
            session_id: SessionId::new(),
            parent_id: None,
            title: Some(title.to_owned()),
            directory: None,
            state,
            created_at_ms: None,
            last_activity_ms: 0,
            last_text: None,
            harness: None,
            model: None,
            queued_messages: 0,
        }
    }

    fn status(state: MachineState, agents: Vec<AgentStatus>, unpushed: u64) -> MachineStatus {
        MachineStatus {
            provider: "some".to_owned(),
            profile: None,
            machine: Machine {
                id: "1".to_owned(),
                name: "web".to_owned(),
                state,
                detail: None,
                stops_at: None,
                size: None,
            },
            asleep: false,
            kept_until: None,
            short: None,
            outdated: None,
            kept_on: None,
            look: Some(MachineLook {
                version: MACHINE_STATUS_VERSION,
                observed_at_ms: current_unix_timestamp_ms(),
                resources: MachineResources::default(),
                checkouts: vec![CheckoutStatus {
                    directory: "web".to_owned(),
                    branch: Some("tabs\u{1b}".to_owned()),
                    uncommitted_files: 1,
                    unpushed_commits: unpushed,
                    stashes: 0,
                    unread: false,
                    pull_request: None,
                }],
                checkouts_unknown: false,
                agents,
                agents_unknown: false,
                commands: Vec::new(),
                running_layers: Vec::new(),
                problems: Vec::new(),
            }),
            problem: None,
        }
    }

    #[test]
    fn what_is_lost_is_named() {
        let agents = vec![
            agent("Fix the tabs", AgentState::Working),
            agent("Docs", AgentState::Finished),
        ];
        let status = status(MachineState::Running, agents, 2);
        let stopped = Losses::of(Ending::Stop, &status, &provider());
        assert_eq!(
            stopped.lines(),
            [
                "session “Fix the tabs” is still working",
                "~/web on tabs : 1 uncommitted file, 2 unpushed commits"
            ]
        );
        let deleted = Losses::of(Ending::Delete, &status, &provider());
        assert_eq!(deleted.lines()[0], "its disk with everything on it");
        assert_eq!(deleted.lines()[1..], stopped.lines());
        // Nothing is left of one that keeps nothing.
        let disposable = MachineProviderInfo {
            disposable: true,
            ..provider()
        };
        assert_eq!(Losses::of(Ending::Stop, &status, &disposable), deleted);
        let existing = MachineProviderInfo {
            existing: true,
            ..provider()
        };
        assert!(Losses::of(Ending::Delete, &status, &existing).is_empty());
    }

    #[test]
    fn nobody_is_asked_where_nothing_is_lost() {
        let mut idle = status(
            MachineState::Running,
            vec![agent("Docs", AgentState::Finished)],
            0,
        );
        idle.look.as_mut().expect("look").checkouts.clear();
        assert!(Losses::of(Ending::Stop, &idle, &provider()).is_empty());
        assert!(!Losses::of(Ending::Delete, &idle, &provider()).is_empty());
        let off = status(MachineState::Stopped, Vec::new(), 3);
        assert!(Losses::of(Ending::Stop, &off, &provider()).is_empty());
    }

    #[test]
    fn an_agent_that_goes_on_by_itself_or_may_work_is_lost() {
        let limited = |goes_on| AgentState::UsageLimit {
            reason: None,
            until_ms: None,
            goes_on,
        };
        for (state, lost) in [
            (AgentState::Unknown, true),
            (limited(true), true),
            (limited(false), false),
            (AgentState::Ended, false),
        ] {
            let mut clean = status(MachineState::Running, vec![agent("Docs", state.clone())], 0);
            clean.look.as_mut().expect("look").checkouts.clear();
            let losses = Losses::of(Ending::Stop, &clean, &provider());
            assert_eq!(losses.sessions.len(), usize::from(lost), "{state:?}");
            assert_eq!(losses.is_empty(), !lost);
        }
    }

    #[test]
    fn work_that_nobody_could_read_may_be_lost() {
        let mut clean = status(MachineState::Running, Vec::new(), 0);
        let look = clean.look.as_mut().expect("look");
        look.checkouts[0].uncommitted_files = 0;
        assert!(Losses::of(Ending::Stop, &clean, &provider()).is_empty());
        let look = clean.look.as_mut().expect("look");
        look.checkouts[0].unread = true;
        look.checkouts_unknown = true;
        let work = Losses::of(Ending::Stop, &clean, &provider()).work;
        assert_eq!(work.len(), 2, "{work:?}");
        assert!(work[0].contains("Git could not tell"));
    }

    #[test]
    fn what_cannot_be_known_is_told() {
        let mut silent = status(MachineState::Running, Vec::new(), 0);
        silent.problem = Some("no answer".to_owned());
        let losses = Losses::of(Ending::Stop, &silent, &provider());
        let unknown = losses.unknown.expect("unknown");
        assert_eq!(unknown, "this was seen 0 minutes ago (no answer)");
        silent.look = None;
        let losses = Losses::of(Ending::Stop, &silent, &provider());
        assert_eq!(losses.lines(), ["nobody could look at it (no answer)"]);
        let losses = Losses::of(Ending::Delete, &silent, &provider());
        let unknown = "perhaps work that was not pushed: nothing is known of it (no answer)";
        assert_eq!(losses.unknown.as_deref(), Some(unknown));
        silent.problem = None;
        silent.look = status(MachineState::Running, Vec::new(), 0).look;
        silent.look.as_mut().expect("look").agents_unknown = true;
        assert!(
            Losses::of(Ending::Stop, &silent, &provider())
                .unknown
                .is_some()
        );
    }
}
