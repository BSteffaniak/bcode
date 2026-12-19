//! Identities and timestamps.
//!
//! Identities that cross the workflow service are their plain values (the BPDL `workflow-model`
//! declares them so); the aliases name what a value identifies. [`DefinitionRef`] and
//! [`SignalKey`] are generated from that declaration and gain their constructors and display
//! here.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::bpdl::workflow_model::{DefinitionRef, SignalKey};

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

/// One execution of one definition. Each run owns exactly one commit line and one lease.
pub type RunId = String;

/// A document address within a run.
pub type DocumentId = String;

/// A stable step path within a definition, such as `review/workers[3]`.
///
/// Distinct from [`TaskId`]: the step key names a place in the definition, and the same key
/// identifies the step across runs.
pub type StepKey = String;

/// Partition of a step's data, reserved for partitioned (asset-style) pipelines.
pub type PartitionKey = String;

/// Identity of an engine instance that may hold run leases.
pub type OwnerId = String;

string_id!(
    /// Caller-chosen key that makes a submission idempotent.
    IdempotencyKey
);

/// A task identity, unique within its run and allocated in creation order. People read it as
/// [`task_label`].
pub type TaskId = u64;

/// How a task identity reads: `t3`.
#[must_use]
pub fn task_label(task: TaskId) -> String {
    format!("t{task}")
}

/// Wall-clock time in milliseconds since the Unix epoch.
pub type Timestamp = u64;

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
