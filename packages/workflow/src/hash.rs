//! Content hashing over canonical JSON.

use bcode_workflow_models::{DefinitionRef, Workflow};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// Lowercase hex SHA-256 of a value's canonical JSON: object keys sorted, no whitespace.
///
/// Equal values hash equally however they were built, whichever map ordering `serde_json` was
/// compiled with.
#[must_use]
pub fn content_hash(value: &Value) -> String {
    let bytes = serde_json::to_vec(&canonical(value)).unwrap_or_default();
    hex::encode(Sha256::digest(&bytes))
}

fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|left, right| left.0.cmp(right.0));
            let mut sorted = Map::new();
            for (key, item) in entries {
                sorted.insert(key.clone(), canonical(item));
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
        other => other.clone(),
    }
}

/// The exact identity of a definition.
///
/// # Errors
///
/// * The definition cannot be represented as JSON.
pub fn definition_ref(workflow: &Workflow) -> Result<DefinitionRef, serde_json::Error> {
    let value = serde_json::to_value(workflow)?;
    Ok(DefinitionRef::new(
        workflow.name.clone(),
        content_hash(&value),
    ))
}
