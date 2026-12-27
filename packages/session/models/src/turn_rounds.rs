//! The open tool round of a turn: what a daemon needs to go on with a turn whose tool calls
//! waited for the user when an earlier daemon stopped.
//!
//! A round is stored only as a pair of `turn_round_changed` events: one that opens it, before a
//! call of the batch waits, and one that closes it, once every call has its result. The terminal
//! event of the turn closes it too. Arguments, permission requests, decisions, start markers and
//! results stay in the canonical events that hold them already.
//!
//! The events use the [`crate::TURN_ROUNDS`] storage feature. While a round is open its session
//! also records [`crate::OPEN_TURN_ROUND`], which keeps builds away that would end the turn.

use serde::{Deserialize, Serialize};

/// Current [`OpenTurnRound`] version.
pub const OPEN_TURN_ROUND_VERSION: u32 = 1;
/// Most calls of a round that is stored.
pub const MAX_TURN_ROUND_CALLS: usize = crate::MAX_TURN_CONTINUATION_MEMBERS;
/// Most bytes of an encoded round that is stored.
pub const MAX_TURN_ROUND_BYTES: usize = crate::MAX_TURN_CONTINUATION_BYTES;

/// Whether the tool round of a turn is open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum TurnRoundState {
    /// Calls of the round wait or run.
    Open {
        /// What is needed to go on with it.
        round: Box<OpenTurnRound>,
    },
    /// Every call has its result; the next model request follows.
    Closed,
}

/// An open tool round.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenTurnRound {
    /// Format; see [`OPEN_TURN_ROUND_VERSION`].
    pub version: u32,
    /// The event that activated the submission of the turn.
    pub activation_sequence: u64,
    /// How many daemons began to go on with the round without reaching the user since. It is
    /// stored before such a daemon does anything else with the round.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub attempts: u32,
    /// Every call of the batch, in the order of the model.
    pub calls: Vec<TurnRoundCall>,
    /// Where the model loop goes on.
    pub resume: TurnRoundResume,
}

/// One call of an [`OpenTurnRound`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnRoundCall {
    /// The call's identity.
    pub tool_call_id: String,
    /// The event that holds its request with the arguments.
    pub request_sequence: u64,
    /// SHA-256 of what was judged: the tool, its owner, the arguments and the owner's facts.
    /// Absent when the call could not be prepared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked: Option<String>,
    /// The client application that provides the tool, when no plugin does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// The permission request that no longer counts, however it was resolved, because the call is
    /// judged differently since. `checked` is what the next request is about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_request: Option<String>,
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde passes the field by reference"
)]
const fn is_zero(value: &u32) -> bool {
    *value == 0
}

/// Private state of the host's model loop. Only the host that wrote it interprets it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnRoundResume {
    /// Name of the host's format.
    pub schema: String,
    /// Version of the host's format.
    pub version: u32,
    /// The state, as JSON.
    pub json: String,
}

impl std::fmt::Debug for TurnRoundResume {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TurnRoundResume")
            .field("schema", &self.schema)
            .field("version", &self.version)
            .field("bytes", &self.json.len())
            .finish_non_exhaustive()
    }
}

impl OpenTurnRound {
    /// Check the version, the identities and the bounds.
    ///
    /// # Errors
    /// Names what is unsupported, missing, repeated or too large.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.version != OPEN_TURN_ROUND_VERSION {
            return Err("turn round version");
        }
        if self.calls.is_empty() || self.calls.len() > MAX_TURN_ROUND_CALLS {
            return Err("turn round calls");
        }
        let mut ids = std::collections::BTreeSet::new();
        for call in &self.calls {
            if call.tool_call_id.trim().is_empty() || !ids.insert(&call.tool_call_id) {
                return Err("turn round call identity");
            }
            if call.request_sequence <= self.activation_sequence {
                return Err("turn round call sequence");
            }
            if [&call.provider, &call.superseded_request]
                .into_iter()
                .flatten()
                .any(|name| name.trim().is_empty())
            {
                return Err("turn round call reference");
            }
            if let Some(checked) = &call.checked {
                crate::validate_turn_continuation_digest(checked)
                    .map_err(|_| "turn round call digest")?;
            }
        }
        if self.resume.schema.trim().is_empty() || self.resume.version == 0 {
            return Err("turn round resume state");
        }
        let bytes = serde_json::to_vec(self).map_err(|_| "turn round encoding")?;
        if bytes.len() > MAX_TURN_ROUND_BYTES {
            return Err("turn round bytes");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round(calls: usize) -> OpenTurnRound {
        OpenTurnRound {
            version: OPEN_TURN_ROUND_VERSION,
            activation_sequence: 1,
            attempts: 0,
            calls: (0..calls)
                .map(|index| TurnRoundCall {
                    tool_call_id: format!("call-{index}"),
                    request_sequence: 2 + index as u64,
                    checked: Some("a".repeat(64)),
                    provider: None,
                    superseded_request: None,
                })
                .collect(),
            resume: TurnRoundResume {
                schema: "host".into(),
                version: 1,
                json: "{\"private\":true}".into(),
            },
        }
    }

    #[test]
    fn a_round_is_bounded_and_refuses_other_versions() {
        assert_eq!(round(MAX_TURN_ROUND_CALLS).validate(), Ok(()));
        assert!(round(MAX_TURN_ROUND_CALLS + 1).validate().is_err());
        assert!(round(0).validate().is_err());
        let mut newer = round(1);
        newer.version += 1;
        assert!(newer.validate().is_err());
        let mut repeated = round(2);
        repeated.calls[1].tool_call_id = "call-0".into();
        assert!(repeated.validate().is_err());
        let mut unnamed = round(1);
        unnamed.calls[0].provider = Some(" ".into());
        assert!(unnamed.validate().is_err());
        let mut large = round(1);
        large.resume.json = "x".repeat(MAX_TURN_ROUND_BYTES);
        assert!(large.validate().is_err());
    }

    #[test]
    fn the_private_state_is_not_shown() {
        assert!(!format!("{:?}", round(1)).contains("private"));
    }
}
