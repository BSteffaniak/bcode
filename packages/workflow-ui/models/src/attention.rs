//! Steps blocked on a person: an agent step whose session waits for a permission decision or
//! for someone's answer, and the requests a person can act on.
//!
//! These are observations. The workflow plugin records what an agent step last saw of its
//! session; nothing here changes how a task runs or what its status is.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::runs::RunSnapshot;
use crate::workflow::TaskId;

/// What an agent step's session waits on a person for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PersonWait {
    /// A tool call waits for a permission decision.
    Permission,
    /// The agent asked a question or waits for a form to be filled in.
    Input,
}

impl PersonWait {
    /// What the step needs, as status text says it (`needs approval`).
    #[must_use]
    pub const fn needs(self) -> &'static str {
        match self {
            Self::Permission => "needs approval",
            Self::Input => "needs an answer",
        }
    }

    /// A one-word form for narrow places (`approval`).
    #[must_use]
    pub const fn short(self) -> &'static str {
        match self {
            Self::Permission => "approval",
            Self::Input => "answer",
        }
    }
}

/// What kind of request a [`PersonRequest`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PersonRequestKind {
    /// A pending permission: approved or denied by its owner.
    Permission,
    /// A pending question or form: answered in its session.
    Question,
}

/// One request a blocked step's session waits on, as the inbox names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonRequest {
    /// The inbox item id (`perm:<permission id>` or `ask:<exchange id>`).
    pub id: String,
    /// The source's own id: the permission id or the exchange id.
    pub source_id: String,
    /// What it is.
    pub kind: PersonRequestKind,
    /// The session asking.
    pub session_id: String,
    /// One line describing it, such as a tool and its most telling argument.
    pub summary: String,
    /// Whether the permission's owner offers to remember an approval.
    #[serde(default)]
    pub can_remember: bool,
    /// Commands that act on it from a shell, most useful first (`bcode inbox approve <id>`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<String>,
}

/// A change in which steps of a run are blocked on a person, as [`BlockedSteps::update`]
/// reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockedChange {
    /// A step became blocked (or now waits for something else).
    Blocked {
        /// The task.
        task: TaskId,
        /// Its step, or its task id when it has no step.
        step: String,
        /// What it waits for.
        wait: PersonWait,
        /// The session waiting, when known.
        session: Option<String>,
    },
    /// A step is no longer blocked.
    Unblocked {
        /// The task.
        task: TaskId,
        /// Its step, or its task id when it has no step.
        step: String,
    },
}

/// Which steps of a followed run are blocked on a person, to report only what changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlockedSteps {
    blocked: BTreeMap<TaskId, (String, PersonWait)>,
}

impl BlockedSteps {
    /// Take in `snapshot`; returns the steps that became blocked and those that no longer
    /// are, in task order.
    pub fn update(&mut self, snapshot: &RunSnapshot) -> Vec<BlockedChange> {
        let now: BTreeMap<TaskId, (String, PersonWait, Option<String>)> = snapshot
            .blocked_tasks()
            .map(|(task, wait)| {
                let step = task
                    .record
                    .step_key
                    .as_ref()
                    .map_or_else(|| task.record.id.to_string(), ToString::to_string);
                (task.record.id, (step, wait, task.child_session.clone()))
            })
            .collect();
        let mut changes = Vec::new();
        for (task, (step, _)) in &self.blocked {
            if !now.contains_key(task) {
                changes.push(BlockedChange::Unblocked {
                    task: *task,
                    step: step.clone(),
                });
            }
        }
        for (task, (step, wait, session)) in &now {
            if self.blocked.get(task).map(|(_, seen)| seen) != Some(wait) {
                changes.push(BlockedChange::Blocked {
                    task: *task,
                    step: step.clone(),
                    wait: *wait,
                    session: session.clone(),
                });
            }
        }
        self.blocked = now
            .into_iter()
            .map(|(task, (step, wait, _))| (task, (step, wait)))
            .collect();
        changes
    }
}

/// The lines a command line prints when `step` becomes blocked: what it waits for and the
/// exact commands that resolve each of `requests`; with none known, where to look.
#[must_use]
pub fn blocked_lines(step: &str, wait: PersonWait, requests: &[PersonRequest]) -> Vec<String> {
    if requests.is_empty() {
        return vec![format!(
            "⚠ {step} {}: run `bcode inbox` to see and resolve it",
            wait.needs()
        )];
    }
    let mut lines = Vec::new();
    for request in requests {
        let needs = match request.kind {
            PersonRequestKind::Permission => PersonWait::Permission.needs(),
            PersonRequestKind::Question => PersonWait::Input.needs(),
        };
        lines.push(format!("⚠ {step} {needs}: {}", request.summary));
        let mut commands = request
            .commands
            .iter()
            .filter(|command| !command.ends_with(" --run"))
            .peekable();
        if commands.peek().is_none() {
            lines.push(format!(
                "  resolve it with `bcode inbox show {}`",
                request.id
            ));
        }
        for command in commands {
            lines.push(format!("  $ {command}"));
        }
    }
    lines
}

/// The line a command line prints when `step` is no longer blocked.
#[must_use]
pub fn unblocked_line(step: &str) -> String {
    format!("{step} continues: nothing waits on a person any more")
}
