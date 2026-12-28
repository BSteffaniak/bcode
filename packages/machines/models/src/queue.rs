//! Starts of machines that wait or are not done: the output of `bcode machine queue --json`.
//!
//! # Compatibility
//!
//! [`MachinesQueue`] carries [`MACHINES_QUEUE_VERSION`]. Fields may be added with defaults within a
//! version. Removing or changing the meaning of a field, or adding a variant to an enum, needs a new
//! version. Whoever reads one refuses a version it does not know.
//!
//! All times are milliseconds since the UNIX epoch.

use serde::{Deserialize, Serialize};

/// Version of [`MachinesQueue`] and the types it contains.
pub const MACHINES_QUEUE_VERSION: u32 = 1;

/// The starts of this computer that are not done.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachinesQueue {
    /// [`MACHINES_QUEUE_VERSION`].
    pub version: u32,
    /// When the question was answered.
    pub observed_at_ms: u64,
    /// Those that wait come first, in the order in which they begin once there is a place.
    pub starts: Vec<QueuedStart>,
}

/// One start of a machine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedStart {
    /// Identifier of the start, which stays when its machine gets another name.
    pub id: String,
    /// What the machine is or will be called.
    pub name: String,
    /// How far it is.
    pub state: QueuedState,
    /// Since when it is wanted.
    pub since_ms: u64,
    /// Whether it goes before those that are not urgent.
    #[serde(default)]
    pub urgent: bool,
    /// The machine whose work goes on there. That goes before everything else, and the new machine is
    /// called so once it has the work.
    #[serde(default)]
    pub moves_on_from: Option<String>,
    /// Whether a command waits for it in a terminal, and gives it up when that ends.
    #[serde(default)]
    pub attended: bool,
    /// The repository it is for, such as `github.com/me/web`.
    #[serde(default)]
    pub repository: Option<String>,
    /// The first line of the task that an agent gets there, shortened.
    #[serde(default)]
    pub task: Option<String>,
    /// The places that it could take, with what it waits for at each.
    #[serde(default)]
    pub waits_for: Vec<QueuedReason>,
    /// When one of these passes at the latest, as far as this computer knows. Somebody else may take
    /// the place first.
    #[serde(default)]
    pub expected_at_ms: Option<u64>,
    /// The machine whose end that is, for a place.
    #[serde(default)]
    pub expected_after: Option<String>,
    /// What keeps it from starting by itself, such as a sign-in that only a terminal can read, or
    /// what is unclear and what happens then.
    #[serde(default)]
    pub problem: Option<String>,
}

/// How far a start is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueuedState {
    /// It waits for a place, and nothing was made.
    Waiting,
    /// Its machine is being made or set up.
    Starting,
    /// Its machine is there and costs what it costs, but the user has to see to it.
    NeedsUser,
    /// Its provider was asked for a machine, and nobody knows whether there is one. It may cost what
    /// it costs, and counts for limits.
    Unclear,
    /// It waited for longer than it may, so that it does not begin by itself any more. The user starts
    /// it or drops it.
    Expired,
}

/// Why a start does not begin at one place.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedReason {
    /// The configured target, or the provider.
    pub target: String,
    /// What is against it, for people.
    pub why: String,
    /// What has to pass.
    pub waits_for: QueuedFor,
    /// When that is certain to pass, where it is.
    #[serde(default)]
    pub until_ms: Option<u64>,
}

/// What a start waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueuedFor {
    /// A place that another machine takes.
    Place,
    /// A new period of a limit.
    Period,
    /// A plan that is filled up again.
    Plan,
}
