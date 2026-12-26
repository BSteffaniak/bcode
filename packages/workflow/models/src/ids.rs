//! Identities and timestamps.
//!
//! Run, task, document, partition, owner and step identities and timestamps are distinct
//! newtypes declared by the BPDL `workflow-model`, so a value of one kind can never be passed
//! where another is expected; each serializes as its plain inner value. [`Timestamp`],
//! [`DefinitionRef`] and [`SignalKey`] gain their arithmetic, constructors and display here.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::bpdl::workflow_model::{DefinitionRef, SignalKey};
pub use crate::bpdl::workflow_model::{
    DocumentId, OwnerId, PartitionKey, RunId, StepKey, TaskId, Timestamp,
};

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
    /// Caller-chosen key that makes a submission idempotent.
    IdempotencyKey
);

/// How a task identity reads: `t3`.
#[must_use]
pub fn task_label(task: TaskId) -> String {
    format!("t{}", task.0)
}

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

impl SignalKey {
    /// Whether a signal under this address can be delivered: neither part is empty, and the
    /// name has no `/`, which separates it from the key.
    #[must_use]
    pub fn is_deliverable(&self) -> bool {
        !self.signal.is_empty() && !self.key.is_empty() && !self.signal.contains('/')
    }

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

/// Orders and hashes a generated record by its fields, in declaration order, as the derive
/// would: the generated types derive equality only.
macro_rules! ordered_by_fields {
    ($name:ident { $($field:ident),+ }) => {
        impl PartialOrd for $name {
            fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
                Some(self.cmp(other))
            }
        }

        impl Ord for $name {
            fn cmp(&self, other: &Self) -> std::cmp::Ordering {
                ($(&self.$field),+).cmp(&($(&other.$field),+))
            }
        }

        impl std::hash::Hash for $name {
            fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
                $(self.$field.hash(state);)+
            }
        }
    };
}

ordered_by_fields!(DefinitionRef { name, hash });
ordered_by_fields!(SignalKey { signal, key });
