//! Binding validation: kind, configuration and input mapping.

use std::collections::BTreeSet;

use bcode_workflow_models::{Diagnostic, TriggerBinding};

use super::{TriggerKinds, effective_config};
use crate::expr::{ExpressionError, ExpressionEvaluator};
use crate::schema;
use crate::validate::TYPE_NAMES;

/// The variables a binding's input mapping may read: `event`, the event's payload, and
/// `trigger`, with the event's `binding`, `workflow`, `kind` and `event_id`.
pub const INPUT_VARIABLES: [&str; 2] = ["event", "trigger"];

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
/// * The input mapping must compile and read only [`INPUT_VARIABLES`].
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
    if let Some(input) = &binding.input {
        let input_field = format!("{field}.input");
        match expressions.analyze(input.source()) {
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
                                "{variable:?} is not in scope in a trigger input mapping; use event or trigger"
                            ),
                        )
                        .on_field(input_field.clone()),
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
                .on_field(input_field),
            ),
        }
    }
    found
}

/// Check a definition's bindings: each one, and that their names are unique.
#[must_use]
pub fn validate_bindings(
    bindings: &[TriggerBinding],
    kinds: &TriggerKinds,
    expressions: &dyn ExpressionEvaluator,
) -> Vec<Diagnostic> {
    let mut found = Vec::new();
    let mut names = BTreeSet::new();
    for (index, binding) in bindings.iter().enumerate() {
        let field = format!("triggers[{index}]");
        found.extend(validate_binding(binding, &field, kinds, expressions));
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
