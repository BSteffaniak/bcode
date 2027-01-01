//! Value-free evidence for observers. Both arbitrary object keys and validation
//! errors (including serde and JSON Schema errors) can contain argument values.

use bcode_plugin_sdk::host_failure::{MAX_SUMMARY_BYTES, bounded_summary};
use jsonschema::error::ValidationErrorKind;
use serde_json::Value;

/// Use schema locations only. Instance paths can include user-supplied map keys.
pub fn schema_violation(schema: &Value, arguments: &Value) -> Option<String> {
    let validator = jsonschema::validator_for(schema).ok()?;
    let error = validator.validate(arguments).err()?;
    if let ValidationErrorKind::Required { property } = error.kind()
        && let Some(name) = property.as_str().filter(|name| identifier(name))
    {
        return Some(format!("{name} is required"));
    }
    let path = error.schema_path().as_str();
    let keyword = error.kind().keyword();
    let field = path
        .rsplit_once("/properties/")
        .and_then(|(_, tail)| tail.split('/').next())
        .filter(|name| identifier(name))
        .unwrap_or("arguments");
    match (keyword, schema.pointer(path)) {
        ("type", Some(Value::String(ty))) => Some(format!("{field} must be {ty}")),
        (_, Some(Value::Number(limit))) => Some(format!("{field} failed {keyword} {limit}")),
        _ => Some(format!("{field} failed {keyword}")),
    }
}

fn identifier(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 48
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

// Resolve fields only against declared properties, including alternatives such as
// tagged union members. Limit work even for a large supplied schema.
fn property<'a>(schema: &'a Value, name: &str) -> Option<&'a Value> {
    schema
        .get("properties")
        .and_then(|properties| properties.get(name))
        .or_else(|| {
            ["anyOf", "oneOf", "allOf"]
                .iter()
                .filter_map(|key| schema.get(key)?.as_array())
                .flatten()
                .take(16)
                .find_map(|branch| branch.get("properties")?.get(name))
        })
}

fn shape(schema: &Value, value: &Value, depth: usize, out: &mut String) {
    match value {
        Value::Object(map) if depth < 4 => {
            out.push('{');
            for (index, (key, child)) in map.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                if out.len() >= MAX_SUMMARY_BYTES - 60 || index >= 12 {
                    out.push_str("...");
                    break;
                }
                let declared = if identifier(key) {
                    property(schema, key)
                } else {
                    None
                };
                out.push_str(declared.map_or("?", |_| key.as_str()));
                out.push(':');
                shape(declared.unwrap_or(&Value::Null), child, depth + 1, out);
            }
            out.push('}');
        }
        Value::Array(items) if depth < 4 => {
            out.push_str("array");
            if let Some(first) = items.first() {
                out.push('[');
                shape(&schema["items"], first, depth + 1, out);
                if items.len() > 1 {
                    out.push_str(", ...");
                }
                out.push(']');
            }
        }
        Value::Object(_) => out.push_str("object"),
        Value::Array(_) => out.push_str("array"),
        Value::Null => out.push_str("null"),
        Value::Bool(_) => out.push_str("boolean"),
        Value::Number(_) => out.push_str("number"),
        Value::String(_) => out.push_str("string"),
    }
}

/// Reconstruct recognized validation rules from schema names and fixed phrases.
/// Never pass through a free-form error, even when it looks like plain text.
fn service_rule(schema: &Value, message: &str) -> Option<String> {
    if message.len() > 256 {
        return None;
    }
    let (schema, message) = if let Some((array, rest)) = message.split_once('[') {
        let (index, rule) = rest.split_once("]: ")?;
        index.parse::<usize>().ok()?;
        let array = array.split_ascii_whitespace().next_back()?;
        (property(schema, array)?.get("items")?, rule)
    } else {
        (schema, message)
    };
    let field = |name: &str| identifier(name) && property(schema, name).is_some();
    let declared_choice = |name: &str, choice: &str| {
        identifier(choice)
            && property(schema, name)
                .and_then(|field| field.get("enum"))
                .and_then(Value::as_array)
                .is_some_and(|values| values.iter().take(32).any(|v| v.as_str() == Some(choice)))
    };
    let words = message.split_ascii_whitespace().collect::<Vec<_>>();
    match words.as_slice() {
        [name, "is", "required"] if field(name) => Some(format!("{name} is required")),
        [name, "must", "not", "be", "empty"] if field(name) => {
            Some(format!("{name} must not be empty"))
        }
        [name, "must", "be", "an", "absolute", "path"] if field(name) => {
            Some(format!("{name} must be an absolute path"))
        }
        [name, "requires", other, ..] if field(name) && field(other.trim_end_matches(',')) => {
            Some(format!("{name} requires {}", other.trim_end_matches(',')))
        }
        [name, .., "cannot", "be", "combined", "with", a, "or", b]
            if field(name) && field(a) && field(b) =>
        {
            Some(format!("{name} cannot be combined with {a} or {b}"))
        }
        [name, state, "requires", "a", other]
            if field(name) && field(other) && declared_choice(name, state) =>
        {
            Some(format!("{name} {state} requires a {other}"))
        }
        [name, "is", "only", "accepted", "with", other, state]
            if field(name) && field(other) && declared_choice(other, state) =>
        {
            Some(format!("{name} is only accepted with {other} {state}"))
        }
        [name, "must", "be", ..]
            if field(name) && property(schema, name)?.get("enum").is_some() =>
        {
            Some(format!("{name} must be a declared enum choice"))
        }
        [_, "needs", "a", first, second, "or", third]
            if field(first.trim_end_matches(',')) && field(second) && field(third) =>
        {
            Some(format!(
                "requires {}, {second} or {third}",
                first.trim_end_matches(',')
            ))
        }
        [_, "needs", first, "or", second] if field(first) && field(second) => {
            Some(format!("requires {first} or {second}"))
        }
        _ => None,
    }
}

/// Describe the failed rule and a bounded sample of field types for observer evidence.
#[must_use]
pub fn rejection_summary(
    schema: &Value,
    arguments: &Value,
    message: Option<&str>,
    violation: Option<&str>,
) -> String {
    let rule = message.and_then(|message| service_rule(schema, message));
    let rule = rule
        .as_deref()
        .or(violation)
        .unwrap_or("tool validation failed (detail withheld)");
    // Reserve space for field evidence even when several identifiers are long.
    let rule = &rule[..rule.floor_char_boundary(rule.len().min(MAX_SUMMARY_BYTES / 2))];
    let mut summary = format!("{rule}; fields: ");
    shape(schema, arguments, 0, &mut summary);
    bounded_summary(&summary)
}
