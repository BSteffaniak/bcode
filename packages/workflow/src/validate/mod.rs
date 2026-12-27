//! Definition validation.
//!
//! The validator reports every problem it finds as a [`Diagnostic`] with a stable code, a step
//! path and a severity; it never stops at the first problem and never panics. It checks:
//!
//! * structure: step keys, `needs` references and cycles, and the shape of every step kind's
//!   fields and bodies;
//! * expressions: that each compiles, and that it reads only variables in scope: `input`,
//!   `params`, `steps.<key>` for steps it needs (directly or transitively), and the variables
//!   its enclosing `map` (`item`, `index`) or `loop` (`iteration`, `previous`) binds;
//! * schemas: that every JSON Schema in the definition is itself valid;
//! * trigger bindings: that each kind is known, its configuration matches the kind's schema,
//!   and its input mapping compiles and reads only `event` and `trigger`.
//!
//! The engine runs the same checks when it admits a run and when it applies a plan edit, and
//! checks run inputs and signal values against the declared schemas with [`check_value`], and
//! step outputs with [`crate::schema::check_value`].

mod steps;
mod structure;

use std::collections::BTreeSet;

use bcode_workflow_models::{Diagnostic, Expr, Schema, Step, Workflow};
use serde_json::Value;

pub use self::structure::key_problem;
use crate::expr::{ExpressionError, ExpressionEvaluator};
use crate::schema;
use crate::trigger::{self, TriggerKinds};

/// Identifiers an expression may use that are not variables: CEL type names.
pub(crate) const TYPE_NAMES: [&str; 12] = [
    "bool",
    "bytes",
    "double",
    "duration",
    "dyn",
    "int",
    "list",
    "map",
    "null_type",
    "string",
    "timestamp",
    "uint",
];

/// The variables expressions of a block may read besides `steps`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    variables: BTreeSet<String>,
}

impl Scope {
    /// A run's root block: `input` and `params`.
    #[must_use]
    pub fn root() -> Self {
        Self::with(["input", "params"])
    }

    /// A scope with exactly `variables`, plus `input` and `params`.
    #[must_use]
    pub fn with<I, S>(variables: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut scope = Self {
            variables: variables.into_iter().map(Into::into).collect(),
        };
        scope.variables.insert("input".into());
        scope.variables.insert("params".into());
        scope
    }

    /// The scope of a block task whose inherited scope object is `scope`: its keys, plus
    /// `input` and `params`.
    #[must_use]
    pub fn of_block_scope(scope: &Value) -> Self {
        Self::with(
            scope
                .as_object()
                .map_or_default(|entries| entries.keys().cloned().collect::<Vec<_>>()),
        )
    }

    /// This scope extended with `variables`.
    #[must_use]
    pub fn extend(&self, variables: &[&str]) -> Self {
        let mut scope = self.clone();
        scope
            .variables
            .extend(variables.iter().map(|name| (*name).to_owned()));
        scope
    }

    fn contains(&self, name: &str) -> bool {
        self.variables.contains(name)
    }
}

/// The step path of `key` in the block at `prefix`.
fn step_path(prefix: Option<&str>, key: &str) -> String {
    prefix.map_or_else(|| key.to_owned(), |prefix| format!("{prefix}/{key}"))
}

/// Where an expression sits and what it may read.
struct ExprSite<'a> {
    step: Option<&'a str>,
    field: &'a str,
    scope: &'a Scope,
    /// The steps of the enclosing block; `None` where `steps` is empty.
    block: Option<&'a BTreeSet<String>>,
    /// The steps whose outputs are settled when the expression runs.
    available: Option<&'a BTreeSet<String>>,
}

/// Validates definitions.
pub struct Validator<'a> {
    expressions: &'a dyn ExpressionEvaluator,
    triggers: &'a TriggerKinds,
    diagnostics: Vec<Diagnostic>,
}

impl<'a> Validator<'a> {
    /// A validator that compiles expressions with `expressions` and knows the built-in trigger
    /// kinds.
    #[must_use]
    pub fn new(expressions: &'a dyn ExpressionEvaluator) -> Self {
        Self::with_triggers(expressions, TriggerKinds::builtins())
    }

    /// A validator that checks trigger bindings against `triggers`.
    #[must_use]
    pub fn with_triggers(
        expressions: &'a dyn ExpressionEvaluator,
        triggers: &'a TriggerKinds,
    ) -> Self {
        Self {
            expressions,
            triggers,
            diagnostics: Vec::new(),
        }
    }

    /// The diagnostics found so far.
    #[must_use]
    pub fn finish(self) -> Vec<Diagnostic> {
        self.diagnostics
    }

    fn push(&mut self, diagnostic: Diagnostic) {
        self.diagnostics.push(diagnostic);
    }

    /// Check a whole definition.
    pub fn workflow(&mut self, workflow: &Workflow) {
        if let Some(problem) = name_problem(&workflow.name) {
            self.push(Diagnostic::error("invalid_name", problem).on_field("name"));
        }
        for (field, schema) in [
            ("input", &workflow.input),
            ("output", &workflow.output),
            ("params", &workflow.params),
        ] {
            if let Some(schema) = schema {
                self.schema(None, field, schema);
            }
        }
        if workflow.steps.is_empty() {
            self.push(
                Diagnostic::warning("empty_workflow", "the definition has no steps")
                    .on_field("steps"),
            );
        }
        if let Some(retry) = &workflow.policy.retry {
            self.retry(None, "policy.retry", retry);
        }
        if workflow.policy.limits.max_concurrency == Some(0) {
            self.push(
                Diagnostic::error("invalid_limit", "max_concurrency must be at least 1")
                    .on_field("policy.limits.max_concurrency"),
            );
        }
        if workflow.policy.pool.as_deref() == Some("") {
            self.push(
                Diagnostic::error("invalid_pool", "the pool name must not be empty")
                    .on_field("policy.pool"),
            );
        }
        if let Some(profile) = &workflow.policy.permissions {
            self.push(unsupported_permissions(profile));
        }
        self.diagnostics.extend(trigger::validate_bindings(
            workflow,
            self.triggers,
            self.expressions,
        ));
        self.block(
            &workflow.steps,
            workflow.output_from.as_ref(),
            None,
            &Scope::root(),
        );
    }

    /// Check one block's steps and output expression, reporting under `prefix`.
    pub fn block(
        &mut self,
        steps: &[Step],
        output_from: Option<&Expr>,
        prefix: Option<&str>,
        scope: &Scope,
    ) {
        let graph = structure::check(steps, prefix, &mut self.diagnostics);
        for step in steps {
            let available = graph.upstream.get(&step.key);
            self.step(step, prefix, scope, Some(&graph.keys), available);
        }
        if let Some(output_from) = output_from {
            self.expression(
                output_from,
                &ExprSite {
                    step: prefix,
                    field: "output_from",
                    scope,
                    block: Some(&graph.keys),
                    available: Some(&graph.keys),
                },
            );
        }
    }

    fn schema(&mut self, step: Option<&str>, field: &str, schema: &Schema) {
        if let Err(problem) = schema::check_schema(&schema.0) {
            let diagnostic = Diagnostic::error("invalid_schema", problem).on_field(field);
            self.push(match step {
                Some(step) => diagnostic.at_step(step),
                None => diagnostic,
            });
        }
    }

    fn retry(
        &mut self,
        step: Option<&str>,
        field: &str,
        retry: &bcode_workflow_models::RetryPolicy,
    ) {
        let mut found = Vec::new();
        if retry.max_attempts == 0 {
            found.push(Diagnostic::error(
                "invalid_retry",
                "max_attempts counts the first attempt and must be at least 1",
            ));
        }
        if retry.multiplier_percent < 100 {
            found.push(Diagnostic::warning(
                "shrinking_backoff",
                "multiplier_percent below 100 shortens each backoff",
            ));
        }
        for diagnostic in found {
            let diagnostic = diagnostic.on_field(field);
            self.push(match step {
                Some(step) => diagnostic.at_step(step),
                None => diagnostic,
            });
        }
    }

    fn expression(&mut self, expr: &Expr, site: &ExprSite<'_>) {
        let references = match self.expressions.analyze(expr.source()) {
            Ok(Some(references)) => references,
            Ok(None) => return,
            Err(error) => {
                self.push(expression_diagnostic(site.step, site.field, &error));
                return;
            }
        };
        let at = |diagnostic: Diagnostic| {
            let diagnostic = diagnostic.on_field(site.field);
            match site.step {
                Some(step) => diagnostic.at_step(step),
                None => diagnostic,
            }
        };
        for variable in &references.variables {
            if variable == "steps" || site.scope.contains(variable) {
                continue;
            }
            if TYPE_NAMES.contains(&variable.as_str()) {
                continue;
            }
            self.push(at(Diagnostic::error(
                "unknown_variable",
                format!("{variable:?} is not in scope here"),
            )));
        }
        let Some(block) = site.block else {
            if references.variables.contains("steps") {
                self.push(at(Diagnostic::error(
                    "steps_unavailable",
                    "no step outputs are in scope here",
                )));
            }
            return;
        };
        for key in &references.steps {
            if !block.contains(key) {
                self.push(at(Diagnostic::error(
                    "unknown_step_reference",
                    format!("reads steps.{key}, which is not a step of this block"),
                )));
            } else if !site
                .available
                .is_some_and(|available| available.contains(key))
            {
                self.push(at(Diagnostic::error(
                    "step_not_needed",
                    format!("reads steps.{key}; add {key:?} to needs so it has finished"),
                )));
            }
        }
        if references.dynamic_steps {
            self.push(at(Diagnostic::warning(
                "dynamic_step_reference",
                "reads steps by a computed key, which cannot be checked",
            )));
        }
    }
}

fn expression_diagnostic(step: Option<&str>, field: &str, error: &ExpressionError) -> Diagnostic {
    let diagnostic = match error {
        ExpressionError::Bounds(message) => Diagnostic::error("expression_too_large", message),
        other => Diagnostic::error("invalid_expression", other.to_string()),
    }
    .on_field(field);
    match step {
        Some(step) => diagnostic.at_step(step),
        None => diagnostic,
    }
}

/// Why `name` cannot be a definition name, if it cannot.
#[must_use]
pub fn name_problem(name: &str) -> Option<String> {
    if name.trim().is_empty() {
        return Some("the definition needs a name".into());
    }
    if name.contains('/') || name.chars().any(char::is_whitespace) {
        return Some(format!(
            "definition name {name:?} must not contain / or whitespace"
        ));
    }
    None
}

/// The error for a run or definition that names a permission profile: nothing would enforce it.
#[must_use]
pub fn unsupported_permissions(profile: &str) -> Diagnostic {
    Diagnostic::error(
        "permission_profile_unsupported",
        format!(
            "the permission profile {profile:?} cannot be enforced, so the workflow does not run \
             with it; remove `permissions` and restrict the agent of each step by its own \
             permission rules"
        ),
    )
    .on_field("policy.permissions")
}

/// Check a definition, with the built-in trigger kinds.
#[must_use]
pub fn validate_workflow(
    workflow: &Workflow,
    expressions: &dyn ExpressionEvaluator,
) -> Vec<Diagnostic> {
    validate_workflow_with(workflow, expressions, TriggerKinds::builtins())
}

/// Check a definition, with the trigger kinds in `triggers`.
#[must_use]
pub fn validate_workflow_with(
    workflow: &Workflow,
    expressions: &dyn ExpressionEvaluator,
    triggers: &TriggerKinds,
) -> Vec<Diagnostic> {
    let mut validator = Validator::with_triggers(expressions, triggers);
    validator.workflow(workflow);
    validator.finish()
}

/// Check a block plan: the steps of a block task whose expressions see `scope`, reported
/// under `prefix`.
#[must_use]
pub fn validate_plan(
    steps: &[Step],
    output_from: Option<&Expr>,
    prefix: Option<&str>,
    scope: &Scope,
    expressions: &dyn ExpressionEvaluator,
) -> Vec<Diagnostic> {
    let mut validator = Validator::new(expressions);
    validator.block(steps, output_from, prefix, scope);
    validator.finish()
}

/// The structural problems of one block's steps: keys, `needs` references and cycles.
#[must_use]
pub fn structure_problems(steps: &[Step]) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    structure::check(steps, None, &mut diagnostics);
    diagnostics.retain(Diagnostic::is_error);
    diagnostics
}

/// Check `value` against an optional schema, reporting violations as errors with `code` on
/// `field`.
#[must_use]
pub fn check_value(
    schema: Option<&Schema>,
    value: &Value,
    code: &str,
    field: &str,
) -> Vec<Diagnostic> {
    let Some(schema) = schema else {
        return Vec::new();
    };
    match schema::check_value(&schema.0, value) {
        Ok(()) => Vec::new(),
        Err(violations) => violations
            .into_iter()
            .map(|violation| Diagnostic::error(code, violation).on_field(field))
            .collect(),
    }
}

/// Check a run's input and parameters against the definition's schemas.
#[must_use]
pub fn check_run_values(workflow: &Workflow, input: &Value, params: &Value) -> Vec<Diagnostic> {
    let mut diagnostics = check_value(workflow.input.as_ref(), input, "invalid_input", "input");
    diagnostics.extend(check_value(
        workflow.params.as_ref(),
        params,
        "invalid_params",
        "params",
    ));
    diagnostics
}

/// Render diagnostics as one message.
#[must_use]
pub fn summarize(diagnostics: &[Diagnostic]) -> String {
    diagnostics
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
mod tests;
