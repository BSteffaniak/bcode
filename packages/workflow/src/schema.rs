//! JSON Schema checks for definitions and the values that flow through runs.
//!
//! Schemas are compiled with automatic draft detection; the default draft is 2020-12.
//! References are resolved only inside the schema itself: remote and file references are
//! rejected, so checking a value never performs I/O.

use serde_json::Value;

/// At most this many violations are reported for one value.
const MAX_VIOLATIONS: usize = 8;

fn compile(schema: &Value) -> Result<jsonschema::Validator, String> {
    std::panic::catch_unwind(|| jsonschema::validator_for(schema))
        .map_err(|_| "the schema could not be compiled".to_owned())?
        .map_err(|error| error.to_string())
}

/// Check that `schema` is itself a valid JSON Schema.
///
/// # Errors
///
/// * A description of why the schema is invalid or cannot be compiled.
pub fn check_schema(schema: &Value) -> Result<(), String> {
    compile(schema).map(|_| ())
}

/// Check `value` against `schema`.
///
/// # Errors
///
/// * The schema is invalid: a single description of why.
/// * The value violates the schema: up to eight violations, each naming the value's JSON
///   pointer when it is not the root.
pub fn check_value(schema: &Value, value: &Value) -> Result<(), Vec<String>> {
    let validator = compile(schema).map_err(|error| vec![format!("invalid schema: {error}")])?;
    let violations: Vec<String> = validator
        .iter_errors(value)
        .take(MAX_VIOLATIONS)
        .map(|error| {
            let path = error.instance_path().to_string();
            if path.is_empty() {
                error.to_string()
            } else {
                format!("{path}: {error}")
            }
        })
        .collect();
    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn checks_schemas_and_values() {
        assert!(check_schema(&json!({"type": "object"})).is_ok());
        assert!(check_schema(&json!({"type": "nonsense"})).is_err());
        assert!(check_schema(&json!({"$ref": "https://example.com/schema.json"})).is_err());
        let schema = json!({
            "type": "object",
            "required": ["approved"],
            "properties": {"approved": {"type": "boolean"}}
        });
        assert!(check_value(&schema, &json!({"approved": true})).is_ok());
        let violations = check_value(&schema, &json!({"approved": "yes"})).expect_err("invalid");
        assert!(violations[0].starts_with("/approved"), "{violations:?}");
        assert!(check_value(&json!({"type": 7}), &json!(1)).is_err());
    }
}
