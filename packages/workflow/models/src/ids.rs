//! Identities and timestamps.
//!
//! Run, task, document and step identities are distinct types so a value of one kind can never
//! be passed where another is expected. Every identity serializes as its plain inner value.

use std::fmt;

use serde::{Deserialize, Serialize};

macro_rules! string_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            /// Wrap an existing value.
            #[must_use]
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            /// The inner value.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }

            /// Consume the identity, returning its inner value.
            #[must_use]
            pub fn into_inner(self) -> String {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_owned())
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }
    };
}

string_id!(
    /// One execution of one definition. Each run owns exactly one commit line and one lease.
    RunId
);
string_id!(
    /// A document address within a run.
    DocumentId
);
string_id!(
    /// A stable step path within a definition, such as `review/workers[3]`.
    ///
    /// Distinct from [`TaskId`]: the step key names a place in the definition, and the same key
    /// identifies the step across runs.
    StepKey
);
string_id!(
    /// Partition of a step's data, reserved for partitioned (asset-style) pipelines.
    PartitionKey
);
string_id!(
    /// Caller-chosen key that makes a submission idempotent.
    IdempotencyKey
);
string_id!(
    /// Identity of an engine instance that may hold run leases.
    OwnerId
);

/// A task identity, unique within its run and allocated in creation order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TaskId(pub u64);

impl TaskId {
    /// The numeric value.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for TaskId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "t{}", self.0)
    }
}

/// Wall-clock time in milliseconds since the Unix epoch.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Timestamp(pub u64);

impl Timestamp {
    /// Milliseconds since the Unix epoch.
    #[must_use]
    pub const fn millis(self) -> u64 {
        self.0
    }

    /// This time plus `millis`, saturating at the maximum.
    #[must_use]
    pub const fn plus_millis(self, millis: u64) -> Self {
        Self(self.0.saturating_add(millis))
    }

    /// Milliseconds from `earlier` to this time, or zero when `earlier` is later.
    #[must_use]
    pub const fn since(self, earlier: Self) -> u64 {
        self.0.saturating_sub(earlier.0)
    }
}

/// The exact identity of a definition: its name and content hash.
///
/// Runs and `call` steps pin this identity, so dispatch never re-resolves "latest".
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct DefinitionRef {
    /// The definition's name.
    pub name: String,
    /// Lowercase hex content hash of the canonical definition.
    pub hash: String,
}

impl DefinitionRef {
    /// Build a reference from its parts.
    #[must_use]
    pub fn new(name: impl Into<String>, hash: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            hash: hash.into(),
        }
    }
}

impl fmt::Display for DefinitionRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}@{}", self.name, self.hash)
    }
}

/// The key of one signal wait: the signal's name and the key that names the wait.
///
/// One key serves one wait. A second wait for the same signal uses a new key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SignalKey {
    /// The signal's name, such as `approval`.
    pub signal: String,
    /// The key of one wait, such as `deploy-1`.
    pub key: String,
}

impl SignalKey {
    /// Build a signal key from its parts.
    #[must_use]
    pub fn new(signal: impl Into<String>, key: impl Into<String>) -> Self {
        Self {
            signal: signal.into(),
            key: key.into(),
        }
    }
}

impl fmt::Display for SignalKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.signal, self.key)
    }
}
