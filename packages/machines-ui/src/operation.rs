//! Things that are being done.
use std::{collections::BTreeMap, time::Instant};

use crate::host::{Outcome, Said};
use bcode_machines_ui_models::{Command, MachineKey, MachineStatus, SessionKey};
use tokio::sync::oneshot;

/// One command that was given, until it is done or its failure was seen.
#[derive(Debug)]
pub struct Operation {
    pub id: u64,
    /// Without whether the user agreed to it.
    pub command: Command,
    /// Name of its machine.
    pub name: String,
    /// What it is doing right now.
    pub step: Option<String>,
    pub started: Instant,
    /// Why it failed.
    pub failure: Option<String>,
    /// Cancels the command, once.
    pub cancel: Option<oneshot::Sender<()>>,
    /// Whether the user is led into what comes of it.
    pub enters: bool,
    /// What came of it and when, while its new machine or its session is not listed yet.
    pub outcome: Option<(Outcome, Instant)>,
}

/// What a conversation told that the user said.
#[derive(Clone, Copy, Debug)]
pub struct Known {
    pub said: Said,
    /// It was shown as plain text, which counts places in another way than a transcript.
    pub is_plain: bool,
}

/// A message that the conversation does not have yet.
#[derive(Debug)]
pub struct Sent {
    pub session: SessionKey,
    pub text: String,
    /// Where the same was said before, if it was, as far as that was known.
    pub before: Option<Known>,
    /// When it was written, in seconds since the Unix epoch.
    pub at: u64,
    /// What sends it.
    pub operation: u64,
    /// When it had arrived, or when its agent was last seen busy after that.
    pub arrived: Option<Instant>,
}

/// Messages to one agent that did not arrive, by what sent them, so the first one first.
#[derive(Debug, Default)]
pub struct Returned {
    /// Those that its text begins with again.
    offered: BTreeMap<u64, String>,
    /// Those that wait until its text is no answer to a question.
    pub waiting: BTreeMap<u64, String>,
}

impl Returned {
    /// The text with what waited, in the order in which it was sent. What was written since stays
    /// after it.
    pub fn offer(&mut self, text: &str) -> String {
        let joined = |all: &BTreeMap<u64, String>| {
            let all: Vec<_> = all.values().map(String::as_str).collect();
            all.join("\n")
        };
        let before = joined(&self.offered);
        // Once that was changed or sent, it is as good as written since.
        let ends = |rest: &&str| before.is_empty() || rest.is_empty() || rest.starts_with('\n');
        let since = text.strip_prefix(&before).filter(ends).unwrap_or_else(|| {
            self.offered.clear();
            text
        });
        self.offered.append(&mut self.waiting);
        let returned = joined(&self.offered);
        match since.trim() {
            "" => returned,
            since => format!("{returned}\n{since}"),
        }
    }
}

/// The clocks of two computers differ by less, in seconds.
const CLOCKS: u64 = 60;

impl Sent {
    /// Whether this in its conversation is the message, and not the same text from before.
    pub fn is(&self, now: Known) -> bool {
        // Without one before, the conversation may not have been known yet.
        let is_recent = || now.said.at.is_none_or(|at| at + CLOCKS >= self.at);
        self.before.map_or_else(is_recent, |before| {
            if before.is_plain == now.is_plain {
                return now.said.place > before.said.place;
            }
            // Only their times mean the same in both.
            let times = before.said.at.zip(now.said.at);
            times.map_or_else(is_recent, |(before, now)| now > before)
        })
    }
}

/// Whether a conversation has this text, of which it may show only the beginning and no control
/// characters.
#[must_use]
pub fn is_same(said: &str, text: &str) -> bool {
    let words = |text: &str| {
        let text = text.replace(|letter: char| letter.is_control(), " ");
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    let (said, text) = (words(said), words(text));
    let begins = |begin: &str| !begin.is_empty() && text.starts_with(begin);
    said == text || said.strip_suffix('…').is_some_and(begins)
}

impl Operation {
    pub const fn runs(&self) -> bool {
        self.failure.is_none()
    }

    /// Whether something still happens. What is only not listed yet has happened.
    pub const fn is_under_way(&self) -> bool {
        self.runs() && self.outcome.is_none()
    }

    /// What an agent was asked to do by it.
    pub fn task(&self) -> Option<&str> {
        match &self.command {
            Command::Create(new) => new.task.as_ref().map(|task| &*task.text),
            Command::Task { task, .. } => Some(&task.text),
            _ => None,
        }
    }

    /// Whether it was cancelled and is about to end.
    pub const fn ends(&self) -> bool {
        self.runs() && self.cancel.is_none()
    }

    /// Whether it is about this machine. One that is being created is known by its name.
    pub fn is_about(&self, machine: &MachineStatus) -> bool {
        match &self.command {
            Command::Create(new) => new.name == machine.name,
            command => command.machine() == Some(&machine.key),
        }
    }

    pub fn machine(&self) -> Option<&MachineKey> {
        self.command.machine()
    }

    /// What is going on, or what went wrong.
    pub fn text(&self) -> String {
        let what = self.command.progress();
        match (&self.failure, &self.step) {
            (Some(failure), _) => format!("{what} failed: {failure}"),
            (None, Some(step)) => format!("{what}: {step}"),
            (None, None) => format!("{what}…"),
        }
    }
}
