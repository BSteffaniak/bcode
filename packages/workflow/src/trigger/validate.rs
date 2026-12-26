//! Binding validation: kind, configuration and input mapping.

use std::collections::BTreeSet;

use bcode_workflow_models::{Diagnostic, TriggerBinding, Workflow};
use serde_json::Value;

use super::{TriggerKinds, effective_config};
use crate::expr::{ExpressionError, ExpressionEvaluator, Variables};
use crate::schema;
use crate::validate::TYPE_NAMES;

/// The variables a binding's input, parameters and working directory mappings may read:
/// `event`, the event's payload, and `trigger`, with the event's `binding`, `workflow`, `kind`
/// and `event_id`.
pub const INPUT_VARIABLES: [&str; 2] = ["event", "trigger"];

/// Check that a mapping compiles and reads only [`INPUT_VARIABLES`].
fn check_mapping(
    source: &str,
    field: &str,
    expressions: &dyn ExpressionEvaluator,
    found: &mut Vec<Diagnostic>,
) {
    match expressions.analyze(source) {
        Ok(Some(references)) => {
            for variable in references.variables {
                if INPUT_VARIABLES.contains(&variable.as_str())
                    || TYPE_NAMES.contains(&variable.as_str())
                {
                    continue;
                }
                found.push(
                    Diagnostic::error(
                        "unknown_variable",
                        format!(
                            "{variable:?} is not in scope in a trigger mapping; use event or \
                             trigger"
                        ),
                    )
                    .on_field(field.to_owned()),
                );
            }
        }
        Ok(None) => {}
        Err(error) => found.push(
            match error {
                ExpressionError::Bounds(message) => {
                    Diagnostic::error("expression_too_large", message)
                }
                other => Diagnostic::error("invalid_expression", other.to_string()),
            }
            .on_field(field.to_owned()),
        ),
    }
}

/// Check a binding's mappings against the schemas of `workflow`, the definition it starts.
///
/// What can be known before any event arrives is checked:
///
/// * a workflow whose `params` schema rejects `null` needs a `params` mapping;
/// * a mapping that reads neither `event` nor `trigger` is evaluated, and its value must
///   match the schema;
/// * a mapping that builds an object literal, such as `{'ref': event.ref}`, must supply every
///   property the schema requires, and only properties it declares when it forbids others.
///
/// Values that depend on the event are checked when each event is admitted; an event they
/// do not fit is consumed without a run.
#[must_use]
pub fn validate_binding_target(
    binding: &TriggerBinding,
    field: &str,
    workflow: &Workflow,
    expressions: &dyn ExpressionEvaluator,
) -> Vec<Diagnostic> {
    let mut found = Vec::new();
    let mappings = [
        ("input", binding.input.as_ref(), workflow.input.as_ref()),
        ("params", binding.params.as_ref(), workflow.params.as_ref()),
    ];
    for (what, mapping, schema) in mappings {
        let Some(schema) = schema else {
            continue;
        };
        let at = format!("{field}.{what}");
        let Some(mapping) = mapping else {
            if what == "params" && schema::check_value(&schema.0, &Value::Null).is_err() {
                found.push(
                    Diagnostic::error(
                        "trigger_params_required",
                        format!(
                            "{} takes parameters its params schema requires; map them from the \
                             event with params",
                            workflow.name
                        ),
                    )
                    .on_field(at),
                );
            }
            continue;
        };
        let Ok(Some(references)) = expressions.analyze(mapping.source()) else {
            continue;
        };
        let constant = references
            .variables
            .iter()
            .all(|variable| TYPE_NAMES.contains(&variable.as_str()));
        if constant {
            match expressions.evaluate(mapping.source(), &Variables::new()) {
                Ok(value) => {
                    if let Err(violations) = schema::check_value(&schema.0, &value) {
                        found.extend(violations.into_iter().map(|violation| {
                            Diagnostic::error(
                                "trigger_mapping_mismatch",
                                format!("the {what} mapping does not match the {what} schema: {violation}"),
                            )
                            .on_field(at.clone())
                        }));
                    }
                }
                Err(error) => found.push(
                    Diagnostic::error(
                        "trigger_mapping_mismatch",
                        format!("the {what} mapping fails: {error}"),
                    )
                    .on_field(at.clone()),
                ),
            }
            continue;
        }
        if let Ok(Some(keys)) = expressions.literal_keys(mapping.source()) {
            found.extend(
                object_problems(&schema.0, &keys, what)
                    .into_iter()
                    .map(|problem| {
                        Diagnostic::error("trigger_mapping_mismatch", problem).on_field(at.clone())
                    }),
            );
        }
    }
    found
}

/// What an object with exactly `keys` lacks or has too much for `schema`'s top level.
fn object_problems(schema: &Value, keys: &BTreeSet<String>, what: &str) -> Vec<String> {
    let mut problems = Vec::new();
    let required = schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    for name in required {
        if !keys.contains(name) {
            problems.push(format!(
                "the {what} mapping does not supply {name:?}, which the {what} schema requires"
            ));
        }
    }
    if schema.get("additionalProperties") == Some(&Value::Bool(false)) {
        let declared = schema.get("properties").and_then(Value::as_object);
        for key in keys {
            if !declared.is_some_and(|properties| properties.contains_key(key)) {
                problems.push(format!(
                    "the {what} mapping supplies {key:?}, which the {what} schema does not \
                     allow"
                ));
            }
        }
    }
    problems
}

/// Why `name` cannot name a binding, if it cannot.
fn name_problem(name: &str) -> Option<String> {
    if name.trim().is_empty() {
        return Some("a binding name must not be empty".into());
    }
    if name
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '#' | '/'))
    {
        return Some(format!(
            "binding name {name:?} must not contain whitespace, # or /"
        ));
    }
    None
}

/// Check one binding, reporting under `field` (such as `triggers[0]`).
///
/// * The kind must be set. An unknown kind is a warning: the binding validates, but it does
///   not start until a plugin provides the kind.
/// * A known kind's configuration must match its schema and its own checks.
/// * The input, parameters and working directory mappings must compile and read only
///   [`INPUT_VARIABLES`].
#[must_use]
pub fn validate_binding(
    binding: &TriggerBinding,
    field: &str,
    kinds: &TriggerKinds,
    expressions: &dyn ExpressionEvaluator,
) -> Vec<Diagnostic> {
    let mut found = Vec::new();
    if let Some(name) = &binding.name
        && let Some(problem) = name_problem(name)
    {
        found.push(
            Diagnostic::error("invalid_trigger_name", problem).on_field(format!("{field}.name")),
        );
    }
    if binding.kind.trim().is_empty() {
        found.push(
            Diagnostic::error("invalid_trigger", "a trigger needs a kind")
                .on_field(format!("{field}.kind")),
        );
    } else if let Some(kind) = kinds.get(&binding.kind) {
        let config = effective_config(binding);
        let config_field = format!("{field}.config");
        match schema::check_value(&kind.config_schema(), &config) {
            Ok(()) => {
                if let Err(problem) = kind.check_config(&config) {
                    found.push(
                        Diagnostic::error("invalid_trigger_config", problem).on_field(config_field),
                    );
                }
            }
            Err(violations) => found.extend(violations.into_iter().map(|violation| {
                Diagnostic::error("invalid_trigger_config", violation)
                    .on_field(config_field.clone())
            })),
        }
    } else {
        found.push(
            Diagnostic::warning(
                "unknown_trigger_kind",
                format!(
                    "no installed trigger kind is named {:?}; the binding will not start",
                    binding.kind
                ),
            )
            .on_field(format!("{field}.kind")),
        );
    }
    for (what, mapping) in [
        ("input", &binding.input),
        ("params", &binding.params),
        ("working_directory", &binding.working_directory),
    ] {
        if let Some(mapping) = mapping {
            check_mapping(
                mapping.source(),
                &format!("{field}.{what}"),
                expressions,
                &mut found,
            );
        }
    }
    found
}

/// Check a definition's bindings: each one, its mappings against the definition's schemas,
/// and that their names are unique.
#[must_use]
pub fn validate_bindings(
    workflow: &Workflow,
    kinds: &TriggerKinds,
    expressions: &dyn ExpressionEvaluator,
) -> Vec<Diagnostic> {
    let mut found = Vec::new();
    let mut names = BTreeSet::new();
    for (index, binding) in workflow.triggers.iter().enumerate() {
        let field = format!("triggers[{index}]");
        found.extend(validate_binding(binding, &field, kinds, expressions));
        found.extend(validate_binding_target(
            binding,
            &field,
            workflow,
            expressions,
        ));
        let name = binding.binding_name();
        if !name.is_empty() && !names.insert(name) {
            found.push(
                Diagnostic::error(
                    "duplicate_trigger",
                    format!(
                        "another binding is named {name:?}; name bindings of the same kind with name"
                    ),
                )
                .on_field(format!("{field}.name")),
            );
        }
    }
    found
}
