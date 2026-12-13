//! The expression boundary and its CEL implementation.
//!
//! Definitions store expressions as CEL source text. The engine evaluates them only through
//! [`ExpressionEvaluator`], so the CEL implementation can be replaced without changing any
//! definition, and no CEL type crosses this module's boundary.
//!
//! Evaluation is deterministic: it reads only the JSON variables it is given, and the standard
//! library it exposes has no clock, randomness or I/O. It is bounded by a source length limit,
//! a comprehension iteration budget and a result size limit.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use cel::common::ast::{EntryExpr, Expr, IdedExpr, LiteralValue, operators};

use serde_json::Value;
use thiserror::Error;

/// Variables an expression may read, by name.
pub type Variables = BTreeMap<String, Value>;

/// An expression could not be evaluated.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ExpressionError {
    /// The source is not a valid expression.
    #[error("invalid expression: {0}")]
    Parse(String),
    /// Evaluation failed, for example on a missing field or a type mismatch.
    #[error("evaluation failed: {0}")]
    Evaluation(String),
    /// The expression or its result exceeds a bound.
    #[error("expression exceeds a bound: {0}")]
    Bounds(String),
    /// The result has no JSON representation.
    #[error("result is not JSON: {0}")]
    NotJson(String),
}

/// What an expression reads, found without evaluating it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExpressionReferences {
    /// Free variables, such as `input` or `item`. Names bound by comprehensions are excluded.
    pub variables: BTreeSet<String>,
    /// Step keys read as `steps.<key>` or `steps['<key>']`.
    pub steps: BTreeSet<String>,
    /// `steps` is read in a way whose step keys cannot be known statically, such as
    /// `steps[name]` or `steps` itself.
    pub dynamic_steps: bool,
}

/// Evaluates expression source over JSON variables.
pub trait ExpressionEvaluator: Send + Sync + std::fmt::Debug {
    /// Check that `source` compiles and report what it reads. `None` when this evaluator
    /// cannot analyze expressions; callers then skip checks that need references.
    ///
    /// # Errors
    ///
    /// * The source does not parse, or exceeds a bound.
    fn analyze(&self, source: &str) -> Result<Option<ExpressionReferences>, ExpressionError> {
        let _ = source;
        Ok(None)
    }

    /// The keys of the object `source` builds, when it is a map literal whose keys are all
    /// string literals, such as `{'ref': event.ref}`. `None` for any other expression, or when
    /// this evaluator cannot analyze expressions.
    ///
    /// # Errors
    ///
    /// * The source does not parse, or exceeds a bound.
    fn literal_keys(&self, source: &str) -> Result<Option<BTreeSet<String>>, ExpressionError> {
        let _ = source;
        Ok(None)
    }

    /// Evaluate `source` with `variables` in scope.
    ///
    /// # Errors
    ///
    /// * The source does not parse.
    /// * Evaluation fails or exceeds a bound.
    /// * The result is not representable as JSON.
    fn evaluate(&self, source: &str, variables: &Variables) -> Result<Value, ExpressionError>;

    /// Evaluate `source` and require a boolean result.
    ///
    /// # Errors
    ///
    /// * As [`Self::evaluate`], and when the result is not a boolean.
    fn evaluate_bool(&self, source: &str, variables: &Variables) -> Result<bool, ExpressionError> {
        match self.evaluate(source, variables)? {
            Value::Bool(value) => Ok(value),
            other => Err(ExpressionError::Evaluation(format!(
                "expected a boolean, got {other}"
            ))),
        }
    }
}

/// Bounds applied to every evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExpressionBounds {
    /// Maximum source length in bytes.
    pub max_source_bytes: usize,
    /// Maximum comprehension iterations per evaluation.
    pub max_iterations: u64,
    /// Maximum serialized result size in bytes.
    pub max_result_bytes: usize,
}

impl Default for ExpressionBounds {
    fn default() -> Self {
        Self {
            max_source_bytes: 16 * 1024,
            max_iterations: 100_000,
            max_result_bytes: 4 * 1024 * 1024,
        }
    }
}

/// The CEL implementation of [`ExpressionEvaluator`].
#[derive(Clone)]
pub struct CelEvaluator {
    env: Arc<cel::Env>,
    bounds: ExpressionBounds,
}

impl std::fmt::Debug for CelEvaluator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CelEvaluator")
            .field("bounds", &self.bounds)
            .finish_non_exhaustive()
    }
}

impl Default for CelEvaluator {
    fn default() -> Self {
        Self::new(ExpressionBounds::default())
    }
}

impl CelEvaluator {
    /// An evaluator with the CEL standard library and `bounds`.
    #[must_use]
    pub fn new(bounds: ExpressionBounds) -> Self {
        let mut env = cel::Env::stdlib();
        env.set_options(cel::RuntimeOptions::default().with_max_iterations(bounds.max_iterations));
        Self {
            env: Arc::new(env),
            bounds,
        }
    }
}

impl CelEvaluator {
    fn compile(&self, source: &str) -> Result<cel::Program, ExpressionError> {
        if source.len() > self.bounds.max_source_bytes {
            return Err(ExpressionError::Bounds(format!(
                "source is {} bytes; the limit is {}",
                source.len(),
                self.bounds.max_source_bytes
            )));
        }
        // The parser bounds its own recursion; a panic on unexpected input is still reported
        // as a parse failure rather than unwinding into the caller.
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.env.compile(source)))
            .map_err(|_| ExpressionError::Parse("the parser rejected the expression".into()))?
            .map_err(|error| ExpressionError::Parse(error.to_string().trim().to_owned()))
    }
}

impl ExpressionEvaluator for CelEvaluator {
    fn analyze(&self, source: &str) -> Result<Option<ExpressionReferences>, ExpressionError> {
        let program = self.compile(source)?;
        let mut references = ExpressionReferences::default();
        collect(program.expression(), &mut Vec::new(), &mut references);
        Ok(Some(references))
    }

    fn literal_keys(&self, source: &str) -> Result<Option<BTreeSet<String>>, ExpressionError> {
        let program = self.compile(source)?;
        let Expr::Map(map) = &program.expression().expr else {
            return Ok(None);
        };
        let mut keys = BTreeSet::new();
        for entry in &map.entries {
            let EntryExpr::MapEntry(entry) = &entry.expr else {
                return Ok(None);
            };
            let Some(key) = string_literal(&entry.key) else {
                return Ok(None);
            };
            keys.insert(key.to_owned());
        }
        Ok(Some(keys))
    }

    fn evaluate(&self, source: &str, variables: &Variables) -> Result<Value, ExpressionError> {
        let program = self.compile(source)?;
        let mut context = cel::Context::with_env(Arc::clone(&self.env));
        for (name, value) in variables {
            context.add_variable_from_value(name.clone(), to_cel(value));
        }
        let result = program
            .execute(&context)
            .map_err(|error| ExpressionError::Evaluation(error.to_string()))?;
        let json = result
            .json()
            .map_err(|error| ExpressionError::NotJson(error.to_string()))?;
        let size = serde_json::to_vec(&json).map_or(usize::MAX, |bytes| bytes.len());
        if size > self.bounds.max_result_bytes {
            return Err(ExpressionError::Bounds(format!(
                "result is {size} bytes; the limit is {}",
                self.bounds.max_result_bytes
            )));
        }
        Ok(json)
    }
}

/// The variable `name` refers to, unless a comprehension binds it.
fn free_ident<'a>(expr: &'a IdedExpr, bound: &[&str]) -> Option<&'a str> {
    match &expr.expr {
        Expr::Ident(name) if !bound.contains(&name.as_str()) => Some(name),
        _ => None,
    }
}

fn string_literal(expr: &IdedExpr) -> Option<&str> {
    match &expr.expr {
        Expr::Literal(LiteralValue::String(text)) => Some(text.inner()),
        _ => None,
    }
}

/// Record what `expr` reads. `bound` holds names bound by enclosing comprehensions.
fn collect<'a>(
    expr: &'a IdedExpr,
    bound: &mut Vec<&'a str>,
    references: &mut ExpressionReferences,
) {
    match &expr.expr {
        Expr::Unspecified | Expr::Literal(_) => {}
        Expr::Ident(name) => {
            if !bound.contains(&name.as_str()) {
                references.variables.insert(name.clone());
                if name == "steps" {
                    references.dynamic_steps = true;
                }
            }
        }
        Expr::Select(select) => {
            if free_ident(&select.operand, bound) == Some("steps") {
                references.variables.insert("steps".into());
                references.steps.insert(select.field.clone());
            } else {
                collect(&select.operand, bound, references);
            }
        }
        Expr::Call(call) => {
            let indexes = matches!(
                call.func_name.as_str(),
                operators::INDEX | operators::OPT_INDEX | operators::OPT_SELECT
            );
            if indexes
                && let [target, key] = call.args.as_slice()
                && free_ident(target, bound) == Some("steps")
                && let Some(key) = string_literal(key)
            {
                references.variables.insert("steps".into());
                references.steps.insert(key.to_owned());
                return;
            }
            if let Some(target) = &call.target {
                collect(target, bound, references);
            }
            for argument in &call.args {
                collect(argument, bound, references);
            }
        }
        Expr::Comprehension(comprehension) => {
            collect(&comprehension.iter_range, bound, references);
            collect(&comprehension.accu_init, bound, references);
            let depth = bound.len();
            bound.push(&comprehension.iter_var);
            if let Some(second) = &comprehension.iter_var2 {
                bound.push(second);
            }
            bound.push(&comprehension.accu_var);
            collect(&comprehension.loop_cond, bound, references);
            collect(&comprehension.loop_step, bound, references);
            collect(&comprehension.result, bound, references);
            bound.truncate(depth);
        }
        Expr::List(list) => {
            for element in &list.elements {
                collect(element, bound, references);
            }
        }
        Expr::Map(map) => {
            for entry in &map.entries {
                if let EntryExpr::MapEntry(entry) = &entry.expr {
                    collect(&entry.key, bound, references);
                    collect(&entry.value, bound, references);
                }
            }
        }
        Expr::Struct(structure) => {
            for entry in &structure.entries {
                match &entry.expr {
                    EntryExpr::StructField(field) => collect(&field.value, bound, references),
                    EntryExpr::MapEntry(entry) => {
                        collect(&entry.key, bound, references);
                        collect(&entry.value, bound, references);
                    }
                }
            }
        }
    }
}

/// Convert JSON to a CEL value. Integers that fit `i64` become CEL `int`, so JSON numbers
/// combine with integer literals; larger ones become `uint`.
fn to_cel(value: &Value) -> cel::Value {
    match value {
        Value::Null => cel::Value::Null,
        Value::Bool(value) => cel::Value::Bool(*value),
        Value::Number(number) => number.as_i64().map_or_else(
            || {
                number.as_u64().map_or_else(
                    || cel::Value::Float(number.as_f64().unwrap_or(f64::NAN)),
                    cel::Value::UInt,
                )
            },
            cel::Value::Int,
        ),
        Value::String(text) => cel::Value::String(Arc::new(text.clone())),
        Value::Array(items) => cel::Value::List(Arc::new(items.iter().map(to_cel).collect())),
        Value::Object(entries) => {
            // The CEL crate builds maps only from `HashMap`.
            let map: std::collections::HashMap<String, cel::Value> = entries
                .iter()
                .map(|(key, item)| (key.clone(), to_cel(item)))
                .collect();
            cel::Value::from(map)
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn vars(value: Value) -> Variables {
        serde_json::from_value(value).expect("variables")
    }

    #[test]
    fn evaluates_over_json_variables() {
        let evaluator = CelEvaluator::default();
        let variables = vars(json!({
            "input": {"files": ["a", "b", "c"], "n": 2},
            "steps": {"plan": {"output": {"ok": true}}}
        }));
        assert_eq!(
            evaluator
                .evaluate("size(input.files) + input.n", &variables)
                .expect("sum"),
            json!(5)
        );
        assert_eq!(
            evaluator
                .evaluate("input.n * 10 + 1", &variables)
                .expect("int arithmetic"),
            json!(21)
        );
        assert!(
            evaluator
                .evaluate_bool("steps.plan.output.ok && 'b' in input.files", &variables)
                .expect("bool")
        );
        assert_eq!(
            evaluator
                .evaluate("input.files.map(f, f + '!')", &variables)
                .expect("map"),
            json!(["a!", "b!", "c!"])
        );
        assert_eq!(
            evaluator
                .evaluate("{'k': input.files[0]}", &variables)
                .expect("object"),
            json!({"k": "a"})
        );
    }

    #[test]
    fn reports_parse_and_evaluation_errors() {
        let evaluator = CelEvaluator::default();
        assert!(matches!(
            evaluator.evaluate("1 +", &Variables::new()),
            Err(ExpressionError::Parse(_))
        ));
        assert!(matches!(
            evaluator.evaluate("missing.field", &Variables::new()),
            Err(ExpressionError::Evaluation(_))
        ));
        assert!(matches!(
            evaluator.evaluate_bool("1", &Variables::new()),
            Err(ExpressionError::Evaluation(_))
        ));
    }

    #[test]
    fn analyzes_references() {
        let evaluator = CelEvaluator::default();
        let references = evaluator
            .analyze("steps.plan.output.files.map(f, f + item) + [steps['build'].output, input]")
            .expect("analyze")
            .expect("references");
        assert_eq!(
            references.variables,
            ["input", "item", "steps"].map(String::from).into()
        );
        assert_eq!(references.steps, ["build", "plan"].map(String::from).into());
        assert!(!references.dynamic_steps);
        let dynamic = evaluator
            .analyze("steps[input.name].output")
            .expect("analyze")
            .expect("references");
        assert!(dynamic.dynamic_steps);
        let bound = evaluator
            .analyze("input.xs.all(steps, steps > 0)")
            .expect("analyze")
            .expect("references");
        assert_eq!(bound.variables, ["input"].map(String::from).into());
        assert!(matches!(
            evaluator.analyze("1 +"),
            Err(ExpressionError::Parse(_))
        ));
    }

    #[test]
    fn enforces_bounds() {
        let evaluator = CelEvaluator::new(ExpressionBounds {
            max_source_bytes: 64,
            max_iterations: 10,
            max_result_bytes: 32,
        });
        let long = "1 + ".repeat(40) + "1";
        assert!(matches!(
            evaluator.evaluate(&long, &Variables::new()),
            Err(ExpressionError::Bounds(_))
        ));
        let variables = vars(json!({"xs": (0..100).collect::<Vec<_>>()}));
        assert!(evaluator.evaluate("xs.all(x, x >= 0)", &variables).is_err());
        assert!(matches!(
            evaluator.evaluate(
                "'0123456789012345678901234567890123456789'",
                &Variables::new()
            ),
            Err(ExpressionError::Bounds(_))
        ));
    }
}
