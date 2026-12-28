#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
//! What a control panel for machines knows and what it can ask for.
//!
//! * [`Fleet`] is one snapshot of every machine, its agents and the providers.
//! * [`Conversation`] is the end of one agent's conversation.
//! * [`Command`] is one thing to do on one machine.
//!
//! Nothing here knows a terminal, so that any interface can show the same state. Times are UNIX
//! seconds. Text from machines is expected without control characters.

mod ability;
mod command;
mod conversation;
mod fleet;
mod now;
mod standing;

pub use ability::{Abilities, Ability, OwnAction, Parameter};
pub use command::{
    Answer, Command, Direction, Disk, Ending, NewMachine, NewTask, QuestionAnswer, Replaced,
};
pub use conversation::{Conversation, Entry, Speaker};
pub use fleet::{
    AgentStatus, Allowance, Ask, AskKind, Checkout, Choice, Choices, Configured, Credential, Doing,
    Fleet, Life, MachineKey, MachineStatus, Notes, OffUntil, ProviderState, ProviderStatus,
    Question, Reach, Sample, SessionKey, Snapshot, Usage,
};
pub use now::{MachineUse, Relevance, Turn, relevance};
pub use standing::Standing;
