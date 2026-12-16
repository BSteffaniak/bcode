//! Non-secret correlation for the host-managed ordinary-tool queue.
//!
//! These envelopes carry no authority. Only a host-issued, producer-bound queue endpoint
//! admits them; native arguments, parentage and copied grant identifiers cannot issue one.
use crate::{HarnessContractError, id, text, wire};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Version of the asynchronous host queue protocol (not a plugin service).
pub const MANAGED_TOOL_BRIDGE_VERSION: u16 = 1;
/// Maximum encoded queue message.
pub const MAX_MANAGED_TOOL_MESSAGE_BYTES: usize = 1024 * 1024;
/// Maximum UTF-8 bytes of a wire tool name advertised to an external harness.
pub const MAX_WIRE_TOOL_NAME_BYTES: usize = 64;
/// Maximum bridged tool advertisements carried on one `HarnessOpenRequest`.
pub const MAX_BRIDGED_TOOL_ADVERTISEMENTS: usize = 128;

/// Non-authoritative bridged tool advertisement carried on `HarnessOpenRequest`.
///
/// Advertisements carry zero execution authority: actual discovery, authorization,
/// and dispatch still flow through the host-admitted `bcode.harness.tool-queue/v1` endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedToolAdvertisement {
    /// Canonical Bcode tool name (for example `ocr.extract` or `harness.delegate`).
    pub canonical_name: String,
    /// Deterministic wire tool name exposed to the external harness.
    pub wire_name: String,
    /// Bounded tool description.
    pub description: String,
    /// Canonical JSON Schema object describing the tool's input parameters.
    pub input_schema: Value,
}

impl ManagedToolAdvertisement {
    /// Validate bounded shape and identifiers without granting execution authority.
    ///
    /// # Errors
    /// * Returns [`HarnessContractError::InvalidIdentity`] for malformed canonical or wire names.
    /// * Returns [`HarnessContractError::BoundsExceeded`] for oversized wire names, descriptions,
    ///   or serialized payloads.
    /// * Returns [`HarnessContractError::InvalidShape`] when `input_schema` is not a JSON object.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        id(&self.canonical_name)?;
        validate_wire_tool_name(&self.wire_name)?;
        text(&self.description)?;
        if !self.input_schema.is_object() {
            return Err(HarnessContractError::InvalidShape);
        }
        wire(self, MAX_MANAGED_TOOL_MESSAGE_BYTES)
    }
}

fn validate_wire_tool_name(value: &str) -> Result<(), HarnessContractError> {
    let bytes = value.as_bytes();
    let Some(&first) = bytes.first() else {
        return Err(HarnessContractError::InvalidIdentity);
    };
    if bytes.len() > MAX_WIRE_TOOL_NAME_BYTES {
        return Err(HarnessContractError::BoundsExceeded);
    }
    if !(first.is_ascii_alphanumeric() || first == b'_') {
        return Err(HarnessContractError::InvalidIdentity);
    }
    if !bytes
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(HarnessContractError::InvalidIdentity);
    }
    Ok(())
}

/// Deterministic, reversible bijection between canonical Bcode tool names and wire tool names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ManagedToolNameMap {
    canonical_to_wire: BTreeMap<String, String>,
    wire_to_canonical: BTreeMap<String, String>,
}

impl ManagedToolNameMap {
    /// Build a deterministic, collision-free mapping for a set of canonical tool names.
    ///
    /// Inputs are sorted in `BTreeSet` order before assignment so the host and every plugin
    /// compute identical wire names regardless of input ordering.
    #[must_use]
    pub fn from_canonical_names<I, S>(names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        const HASH_SUFFIX_BYTES: usize = 9; // '_' + 8 lowercase hex digits

        let sorted: BTreeSet<String> = names.into_iter().map(Into::into).collect();
        let mut canonical_to_wire = BTreeMap::new();
        let mut wire_to_canonical = BTreeMap::new();

        for canonical in sorted {
            let mut sanitized = String::with_capacity(canonical.len());
            for ch in canonical.chars() {
                if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                    sanitized.push(ch);
                } else {
                    sanitized.push('_');
                }
            }
            if sanitized.is_empty() || sanitized.starts_with('-') {
                sanitized.insert_str(0, "t_");
            }

            let wire_name = if sanitized.len() <= MAX_WIRE_TOOL_NAME_BYTES
                && !wire_to_canonical.contains_key(&sanitized)
            {
                sanitized
            } else {
                let max_stem = MAX_WIRE_TOOL_NAME_BYTES - HASH_SUFFIX_BYTES;
                let stem_len = sanitized.len().min(max_stem);
                let stem = &sanitized[..stem_len];
                let mut salt = 0_u64;
                loop {
                    let hash = fnv1a_64(canonical.as_bytes(), salt);
                    let folded = ((hash >> 32) ^ hash) & 0xffff_ffff;
                    let candidate = format!("{stem}_{folded:08x}");
                    if !wire_to_canonical.contains_key(&candidate) {
                        break candidate;
                    }
                    salt = salt.wrapping_add(1);
                }
            };

            wire_to_canonical.insert(wire_name.clone(), canonical.clone());
            canonical_to_wire.insert(canonical, wire_name);
        }

        Self {
            canonical_to_wire,
            wire_to_canonical,
        }
    }

    /// Look up the wire name assigned to `canonical`.
    #[must_use]
    pub fn to_wire(&self, canonical: &str) -> Option<&str> {
        self.canonical_to_wire.get(canonical).map(String::as_str)
    }

    /// Look up the canonical name for `wire`.
    #[must_use]
    pub fn to_canonical(&self, wire: &str) -> Option<&str> {
        self.wire_to_canonical.get(wire).map(String::as_str)
    }

    /// Resolve either a wire name or an exact canonical name to the canonical Bcode tool name.
    ///
    /// Wire names are checked first so a collision-disambiguated wire name always maps back to
    /// its exact canonical source.
    #[must_use]
    pub fn resolve_canonical(&self, wire_or_canonical: &str) -> Option<&str> {
        if let Some(canonical) = self.wire_to_canonical.get(wire_or_canonical) {
            return Some(canonical.as_str());
        }
        self.canonical_to_wire
            .get_key_value(wire_or_canonical)
            .map(|(canonical, _)| canonical.as_str())
    }

    /// Whether the map contains no tool names.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.canonical_to_wire.is_empty()
    }

    /// Number of canonical tools in the map.
    #[must_use]
    pub fn len(&self) -> usize {
        self.canonical_to_wire.len()
    }

    /// Iterate over `(canonical_name, wire_name)` pairs in deterministic canonical order.
    pub fn entries(&self) -> impl Iterator<Item = (&str, &str)> {
        self.canonical_to_wire
            .iter()
            .map(|(canonical, wire)| (canonical.as_str(), wire.as_str()))
    }
}

fn fnv1a_64(input: &[u8], salt: u64) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0100_0000_01b3;
    let mut hash = OFFSET_BASIS;
    for &byte in input {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }
    if salt != 0 {
        for byte in salt.to_le_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(PRIME);
        }
    }
    hash
}

/// Request correlated with one response on a host-issued endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedToolRequest {
    /// Exact supported version.
    pub version: u16,
    /// Caller correlation, never authorization.
    pub request_id: String,
    /// Operation on this endpoint's retained grant.
    pub operation: ManagedToolOperation,
}

/// Ordinary tool operations; no shell, arbitrary service routing or grant issuance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum ManagedToolOperation {
    /// Bounded registered-tool discovery, ordered by canonical name.
    Catalog { after: Option<String>, limit: u16 },
    /// Pin producer, arguments, preparation descriptor and authorization facts.
    Prepare {
        invocation_id: String,
        tool_name: String,
        arguments: Value,
    },
    /// Invoke only the exact retained preparation.
    Invoke {
        invocation_id: String,
        preparation_sha256: String,
    },
    /// Inspect canonical state; never authorizes replay.
    Inspect { invocation_id: String },
    /// Request cooperative cancellation; not proof of physical settlement.
    Cancel { invocation_id: String },
}
impl ManagedToolRequest {
    /// Validate shape and allocation limits, without granting authority.
    /// # Errors
    /// Rejects unsupported versions, malformed identifiers and oversized requests.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        if self.version != MANAGED_TOOL_BRIDGE_VERSION {
            return Err(HarnessContractError::UnsupportedVersion);
        }
        id(&self.request_id)?;
        match &self.operation {
            ManagedToolOperation::Catalog { after, limit } => {
                if *limit == 0 || *limit > 64 {
                    return Err(HarnessContractError::BoundsExceeded);
                }
                if let Some(after) = after {
                    id(after)?;
                }
            }
            ManagedToolOperation::Prepare {
                invocation_id,
                tool_name,
                ..
            } => {
                id(invocation_id)?;
                id(tool_name)?;
            }
            ManagedToolOperation::Invoke {
                invocation_id,
                preparation_sha256,
            } => {
                id(invocation_id)?;
                if preparation_sha256.len() != 64
                    || !preparation_sha256.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Err(HarnessContractError::InvalidShape);
                }
            }
            ManagedToolOperation::Inspect { invocation_id }
            | ManagedToolOperation::Cancel { invocation_id } => id(invocation_id)?,
        }
        wire(self, MAX_MANAGED_TOOL_MESSAGE_BYTES)
    }
}

/// Correlated bounded host response. Canonical result payload is the ordinary session result
/// record encoded as JSON, not an adapter-invented result or native observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedToolResponse {
    pub version: u16,
    pub request_id: String,
    pub outcome: ManagedToolOutcome,
}

/// Secret-safe outcomes. Uncertainty never grants another execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum ManagedToolOutcome {
    Catalog {
        tools: Vec<Value>,
        next: Option<String>,
    },
    Prepared {
        invocation_id: String,
        preparation_sha256: String,
    },
    Recorded {
        result: Value,
    },
    Uncertain,
    Missing,
    CancelRequested,
    /// Policy/approval refused before dispatch, without a canonical execution claim.
    Denied,
    /// Invalid/stale/conflicting/unavailable requests disclose no internal error material.
    Rejected,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HarnessOpenRequest;
    use serde_json::json;

    #[test]
    fn name_map_is_deterministic_reversible_and_handles_dots() {
        let map_a =
            ManagedToolNameMap::from_canonical_names(["ocr.extract", "harness.delegate", "read"]);
        let map_b =
            ManagedToolNameMap::from_canonical_names(["read", "ocr.extract", "harness.delegate"]);
        assert_eq!(map_a, map_b);
        assert_eq!(map_a.len(), 3);
        assert!(!map_a.is_empty());

        assert_eq!(map_a.to_wire("ocr.extract"), Some("ocr_extract"));
        assert_eq!(map_a.to_wire("harness.delegate"), Some("harness_delegate"));
        assert_eq!(map_a.to_wire("read"), Some("read"));

        assert_eq!(map_a.to_canonical("ocr_extract"), Some("ocr.extract"));
        assert_eq!(
            map_a.to_canonical("harness_delegate"),
            Some("harness.delegate")
        );
        assert_eq!(map_a.resolve_canonical("ocr_extract"), Some("ocr.extract"));
        assert_eq!(map_a.resolve_canonical("ocr.extract"), Some("ocr.extract"));
        assert_eq!(map_a.resolve_canonical("missing"), None);

        let entries: Vec<(&str, &str)> = map_a.entries().collect();
        assert_eq!(
            entries,
            vec![
                ("harness.delegate", "harness_delegate"),
                ("ocr.extract", "ocr_extract"),
                ("read", "read"),
            ]
        );
    }

    #[test]
    fn name_map_disambiguates_collisions_and_truncates_overlong_names() {
        let long_a = format!("{}.alpha", "segment_".repeat(10));
        let long_b = format!("{}.beta", "segment_".repeat(10));
        let names = [
            "a.b",
            "a_b",
            "-leading-dash",
            "",
            long_a.as_str(),
            long_b.as_str(),
        ];
        let map = ManagedToolNameMap::from_canonical_names(names);
        assert_eq!(map.len(), names.len());

        let mut wires = BTreeSet::new();
        for name in names {
            let wire = map.to_wire(name).expect("assigned wire name");
            assert!(
                validate_wire_tool_name(wire).is_ok(),
                "invalid wire name {wire} for {name}"
            );
            assert!(wire.len() <= MAX_WIRE_TOOL_NAME_BYTES);
            assert_eq!(map.to_canonical(wire), Some(name));
            assert!(wires.insert(wire.to_string()), "duplicate wire name {wire}");
        }

        // a.b sorts before a_b, so a.b gets "a_b" and a_b gets a hashed wire name.
        assert_eq!(map.to_wire("a.b"), Some("a_b"));
        assert_ne!(map.to_wire("a_b"), Some("a_b"));
        // Wire lookup takes precedence over canonical lookup in resolve_canonical.
        assert_eq!(map.resolve_canonical("a_b"), Some("a.b"));
        assert_eq!(
            map.resolve_canonical(map.to_wire("a_b").expect("hashed wire")),
            Some("a_b")
        );
    }

    #[test]
    fn advertisement_and_open_request_validate_bounds_and_uniqueness() {
        let valid = ManagedToolAdvertisement {
            canonical_name: "ocr.extract".into(),
            wire_name: "ocr_extract".into(),
            description: "Extract text from images".into(),
            input_schema: json!({"type": "object", "properties": {}}),
        };
        assert!(valid.validate().is_ok());

        let bad_wire = ManagedToolAdvertisement {
            wire_name: "-bad".into(),
            ..valid.clone()
        };
        assert_eq!(
            bad_wire.validate(),
            Err(HarnessContractError::InvalidIdentity)
        );

        let overlong_wire = ManagedToolAdvertisement {
            wire_name: "a".repeat(MAX_WIRE_TOOL_NAME_BYTES + 1),
            ..valid.clone()
        };
        assert_eq!(
            overlong_wire.validate(),
            Err(HarnessContractError::BoundsExceeded)
        );

        let bad_schema = ManagedToolAdvertisement {
            input_schema: json!("not-an-object"),
            ..valid.clone()
        };
        assert_eq!(
            bad_schema.validate(),
            Err(HarnessContractError::InvalidShape)
        );

        let mut open = HarnessOpenRequest {
            context: None,
            open_id: "open-1".into(),
            session_id: "session-1".into(),
            generation: 1,
            working_directory: "/tmp".into(),
            resume: None,
            parent_assistance: None,
            bridged_tools: Vec::new(),
        };
        let encoded = serde_json::to_string(&open).expect("serialize");
        assert!(!encoded.contains("bridged_tools"));
        assert!(open.validate().is_ok());

        open.bridged_tools = vec![valid.clone()];
        assert!(open.validate().is_ok());

        // Duplicate canonical name rejected
        open.bridged_tools = vec![
            valid.clone(),
            ManagedToolAdvertisement {
                wire_name: "ocr_extract_2".into(),
                ..valid.clone()
            },
        ];
        assert_eq!(open.validate(), Err(HarnessContractError::InvalidShape));

        // Duplicate wire name rejected
        open.bridged_tools = vec![
            valid.clone(),
            ManagedToolAdvertisement {
                canonical_name: "ocr.other".into(),
                ..valid
            },
        ];
        assert_eq!(open.validate(), Err(HarnessContractError::InvalidShape));

        // Excess advertisement count rejected
        open.bridged_tools = (0..=MAX_BRIDGED_TOOL_ADVERTISEMENTS)
            .map(|idx| ManagedToolAdvertisement {
                canonical_name: format!("tool.{idx}"),
                wire_name: format!("tool_{idx}"),
                description: "desc".into(),
                input_schema: json!({"type": "object"}),
            })
            .collect();
        assert_eq!(open.validate(), Err(HarnessContractError::BoundsExceeded));
    }
}
