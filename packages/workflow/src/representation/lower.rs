//! Lowering author shorthands to the canonical model's shape.
//!
//! Every format is first read into a generic JSON tree. Lowering rewrites the shorthands below
//! in place, so the tree deserializes directly into the canonical model:
//!
//! | Shorthand | Canonical |
//! |---|---|
//! | `needs = "build"` | `needs = ["build"]` |
//! | `when = false` | `when = "false"` |
//! | `kind = "shell.exec"` or `kind = "shell.exec@2"` | `kind = "plugin"`, `plugin`, `op`, `version` (default 1) |
//! | `timeout = "5m"` | `timeout_ms = 300000` |
//! | `duration = "30s"` (sleep) | `duration_ms = 30000` |
//! | `retry = 3` | `retry = { max_attempts = 3 }` |
//! | `response = "text"` (agent) | `response = { type = "text" }` |
//! | `body = { steps = [...] }` | `body = { block = { steps = [...] } }` |
//! | `body = { kind = ..., ... }` | `body = { step = { key = "body", kind = ..., ... } }` |
//!
//! Lowering records where each step came from, so findings about the canonical model can be
//! reported at their source position.

use std::collections::BTreeMap;

use bcode_workflow_models::Diagnostic;
use serde_json::{Map, Value, json};

/// The step kinds the canonical model names directly.
const BUILTIN_KINDS: [&str; 8] = [
    "agent", "call", "map", "loop", "wait", "sleep", "script", "plugin",
];

/// The key TOML gives datetimes when they are read into a generic tree.
const TOML_DATETIME: &str = "$__toml_private_datetime";

/// What lowering learned about the source.
#[derive(Debug, Clone, Default)]
pub struct Lowered {
    /// Findings, such as an unreadable duration.
    pub diagnostics: Vec<Diagnostic>,
    /// Step path to the source path of the step's table.
    pub steps: BTreeMap<String, String>,
    /// Lowered path prefixes that came from a different source path, longest first once
    /// sorted by [`Self::source_path`].
    rewrites: Vec<(String, String)>,
}

impl Lowered {
    /// The source path of a path in the lowered tree.
    #[must_use]
    pub fn source_path(&self, lowered: &str) -> String {
        let best = self
            .rewrites
            .iter()
            .filter(|(prefix, _)| {
                lowered.strip_prefix(prefix.as_str()).is_some_and(|rest| {
                    rest.is_empty() || rest.starts_with('.') || rest.starts_with('[')
                })
            })
            .max_by_key(|(prefix, _)| prefix.len());
        match best {
            Some((prefix, source)) => format!("{source}{}", &lowered[prefix.len()..]),
            None => lowered.to_owned(),
        }
    }
}

fn join(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_owned()
    } else {
        format!("{path}.{key}")
    }
}

fn step_path(prefix: Option<&str>, key: &str) -> String {
    prefix.map_or_else(|| key.to_owned(), |prefix| format!("{prefix}/{key}"))
}

/// Replace TOML datetime tables with their text.
pub fn normalize(value: &mut Value) {
    match value {
        Value::Object(entries) => {
            if entries.len() == 1
                && let Some(Value::String(text)) = entries.get(TOML_DATETIME)
            {
                *value = Value::String(text.clone());
                return;
            }
            for item in entries.values_mut() {
                normalize(item);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(normalize),
        _ => {}
    }
}

/// Parse a duration: a whole number of milliseconds, or text such as `250ms`, `30s`, `5m`,
/// `2h` or `1d`.
///
/// # Errors
///
/// * The value is not a non-negative whole number or such text, or it overflows.
pub fn parse_duration(value: &Value) -> Result<u64, String> {
    if let Some(millis) = value.as_u64() {
        return Ok(millis);
    }
    let Some(text) = value.as_str() else {
        return Err(format!("expected a duration such as \"30s\", got {value}"));
    };
    let text = text.trim();
    let split = text
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(text.len());
    let (digits, unit) = text.split_at(split);
    let amount: u64 = digits
        .parse()
        .map_err(|_| format!("expected a duration such as \"30s\", got {text:?}"))?;
    let scale: u64 = match unit.trim() {
        "" | "ms" => 1,
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        other => {
            return Err(format!(
                "unknown duration unit {other:?}; use ms, s, m, h or d"
            ));
        }
    };
    amount
        .checked_mul(scale)
        .ok_or_else(|| format!("duration {text:?} is too large"))
}

impl Lowered {
    fn error(&mut self, code: &str, field: String, message: String) {
        self.diagnostics
            .push(Diagnostic::error(code, message).on_field(field));
    }

    /// Lower a definition tree in place.
    pub fn workflow(&mut self, value: &mut Value) {
        let Value::Object(entries) = value else {
            return;
        };
        if let Some(Value::Array(steps)) = entries.get_mut("steps") {
            for (index, step) in steps.iter_mut().enumerate() {
                let path = format!("steps[{index}]");
                self.step(step, &path, &path, None, None);
            }
        }
        if let Some(Value::Object(policy)) = entries.get_mut("policy") {
            Self::retry(policy);
        }
    }

    fn retry(entries: &mut Map<String, Value>) {
        if let Some(Value::Number(attempts)) = entries.get("retry") {
            let attempts = attempts.clone();
            entries.insert("retry".into(), json!({ "max_attempts": attempts }));
        }
    }

    fn duration(&mut self, entries: &mut Map<String, Value>, from: &str, to: &str, path: &str) {
        let Some(value) = entries.remove(from) else {
            return;
        };
        if entries.contains_key(to) {
            self.error(
                "conflicting_fields",
                join(path, from),
                format!("set either {from} or {to}, not both"),
            );
            return;
        }
        match parse_duration(&value) {
            Ok(millis) => {
                entries.insert(to.into(), json!(millis));
            }
            Err(message) => self.error("invalid_duration", join(path, from), message),
        }
    }

    /// Lower a step at `source` (its path in the author's tree) and `lowered` (its path in the
    /// lowered tree), inside the block at `prefix`.
    fn step(
        &mut self,
        value: &mut Value,
        source: &str,
        lowered: &str,
        prefix: Option<&str>,
        default_key: Option<&str>,
    ) {
        let Value::Object(entries) = value else {
            return;
        };
        if let Some(key) = default_key
            && !entries.contains_key("key")
        {
            entries.insert("key".into(), Value::String(key.to_owned()));
        }
        let path = match entries.get("key") {
            Some(Value::String(key)) => Some(step_path(prefix, key)),
            _ => None,
        };
        if let Some(path) = &path {
            self.steps.insert(path.clone(), source.to_owned());
        }
        if let Some(Value::String(need)) = entries.get("needs") {
            let need = need.clone();
            entries.insert("needs".into(), json!([need]));
        }
        if let Some(Value::Bool(holds)) = entries.get("when") {
            let holds = *holds;
            entries.insert("when".into(), Value::String(holds.to_string()));
        }
        self.duration(entries, "timeout", "timeout_ms", source);
        Self::retry(entries);
        if let Some(Value::String(kind)) = entries.get("kind")
            && !BUILTIN_KINDS.contains(&kind.as_str())
            && let Some((plugin, op)) = kind.clone().split_once('.')
        {
            let (op, version) = op.split_once('@').map_or((op, None), |(op, version)| {
                (op, Some(version.parse::<u32>().map_err(|_| version)))
            });
            let version = match version {
                Some(Err(_)) => {
                    self.error(
                        "invalid_kind",
                        join(source, "kind"),
                        format!("{kind:?} has an invalid version after @"),
                    );
                    None
                }
                Some(Ok(version)) => Some(version),
                None => None,
            };
            entries.insert("kind".into(), json!("plugin"));
            entries.insert("plugin".into(), json!(plugin));
            entries.insert("op".into(), json!(op));
            if let Some(version) = version {
                entries.insert("version".into(), json!(version));
            } else {
                entries.entry("version").or_insert(json!(1));
            }
        }
        match entries.get("kind").and_then(Value::as_str) {
            Some("sleep") => self.duration(entries, "duration", "duration_ms", source),
            Some("agent") => {
                if let Some(Value::String(response)) = entries.get("response") {
                    let response = response.clone();
                    entries.insert("response".into(), json!({ "type": response }));
                }
            }
            Some("map" | "loop") => {
                if let Some(body) = entries.get_mut("body") {
                    self.body(
                        body,
                        &join(source, "body"),
                        &join(lowered, "body"),
                        path.as_deref(),
                    );
                }
            }
            _ => {}
        }
    }

    fn body(&mut self, value: &mut Value, source: &str, lowered: &str, prefix: Option<&str>) {
        let Value::Object(entries) = value else {
            return;
        };
        if entries.contains_key("block") || entries.contains_key("step") {
            if let Some(block) = entries.get_mut("block") {
                self.block(
                    block,
                    &join(source, "block"),
                    &join(lowered, "block"),
                    prefix,
                );
            }
            if let Some(step) = entries.get_mut("step") {
                self.step(
                    step,
                    &join(source, "step"),
                    &join(lowered, "step"),
                    prefix,
                    Some("body"),
                );
            }
            return;
        }
        let wrapper = if entries.contains_key("kind") {
            "step"
        } else {
            "block"
        };
        let mut inner = Value::Object(std::mem::take(entries));
        let inner_lowered = join(lowered, wrapper);
        self.rewrites
            .push((inner_lowered.clone(), source.to_owned()));
        if wrapper == "step" {
            self.step(&mut inner, source, &inner_lowered, prefix, Some("body"));
        } else {
            self.block(&mut inner, source, &inner_lowered, prefix);
        }
        entries.insert(wrapper.into(), inner);
    }

    fn block(&mut self, value: &mut Value, source: &str, lowered: &str, prefix: Option<&str>) {
        if let Some(Value::Array(steps)) = value.get_mut("steps") {
            for (index, step) in steps.iter_mut().enumerate() {
                self.step(
                    step,
                    &format!("{source}.steps[{index}]"),
                    &format!("{lowered}.steps[{index}]"),
                    prefix,
                    None,
                );
            }
        }
    }
}

fn is_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Bool(flag) => !flag,
        Value::Number(number) => number.as_f64() == Some(0.0),
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(entries) => entries.values().all(is_empty),
    }
}

/// Paths of fields in `authored` that the canonical model dropped.
///
/// Those are misspelled or unknown fields. Fields holding an empty or default-looking value
/// are not reported, because the canonical form omits those too.
pub fn dropped_fields(authored: &Value, canonical: &Value, path: &str, out: &mut Vec<String>) {
    match (authored, canonical) {
        (Value::Object(authored), Value::Object(canonical)) => {
            for (key, value) in authored {
                let field = join(path, key);
                match canonical.get(key) {
                    Some(kept) => dropped_fields(value, kept, &field, out),
                    None if !is_empty(value) => out.push(field),
                    None => {}
                }
            }
        }
        (Value::Array(authored), Value::Array(canonical)) => {
            for (index, (value, kept)) in authored.iter().zip(canonical).enumerate() {
                dropped_fields(value, kept, &format!("{path}[{index}]"), out);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_durations() {
        assert_eq!(parse_duration(&json!(1500)), Ok(1500));
        assert_eq!(parse_duration(&json!("250ms")), Ok(250));
        assert_eq!(parse_duration(&json!("30s")), Ok(30_000));
        assert_eq!(parse_duration(&json!("5m")), Ok(300_000));
        assert_eq!(parse_duration(&json!("2h")), Ok(7_200_000));
        assert_eq!(parse_duration(&json!("1d")), Ok(86_400_000));
        assert!(parse_duration(&json!("5 weeks")).is_err());
        assert!(parse_duration(&json!("-1s")).is_err());
        assert!(parse_duration(&json!("99999999999999999999d")).is_err());
        assert!(parse_duration(&json!(true)).is_err());
    }

    #[test]
    fn lowers_shorthands_and_records_sources() {
        let mut tree = json!({
            "name": "demo",
            "policy": {"retry": 2},
            "steps": [
                {"key": "build", "kind": "shell.exec@2", "timeout": "1m", "retry": 3},
                {"key": "fan", "kind": "map", "over": "input.xs", "needs": "build",
                 "body": {"steps": [{"key": "inner", "kind": "sleep", "duration": "1s",
                                      "when": true}]}},
                {"key": "again", "kind": "loop", "max": 2,
                 "body": {"kind": "agent", "prompt": "go", "response": "text"}}
            ]
        });
        let mut lowered = Lowered::default();
        lowered.workflow(&mut tree);
        assert!(lowered.diagnostics.is_empty(), "{:?}", lowered.diagnostics);
        assert_eq!(tree["policy"]["retry"], json!({"max_attempts": 2}));
        assert_eq!(tree["steps"][0]["kind"], "plugin");
        assert_eq!(tree["steps"][0]["plugin"], "shell");
        assert_eq!(tree["steps"][0]["op"], "exec");
        assert_eq!(tree["steps"][0]["version"], 2);
        assert_eq!(tree["steps"][0]["timeout_ms"], 60_000);
        assert_eq!(tree["steps"][1]["needs"], json!(["build"]));
        let inner = &tree["steps"][1]["body"]["block"]["steps"][0];
        assert_eq!(inner["duration_ms"], 1_000);
        assert_eq!(inner["when"], "true");
        let body = &tree["steps"][2]["body"]["step"];
        assert_eq!(body["key"], "body");
        assert_eq!(body["response"], json!({"type": "text"}));
        assert_eq!(lowered.steps["fan/inner"], "steps[1].body.steps[0]");
        assert_eq!(lowered.steps["again/body"], "steps[2].body");
        assert_eq!(
            lowered.source_path("steps[1].body.block.steps[0].when"),
            "steps[1].body.steps[0].when"
        );
        assert_eq!(lowered.source_path("steps[0].kind"), "steps[0].kind");
    }
}
