//! The expression boundary and its CEL implementation.
//!
//! Definitions store expressions as CEL source text. The engine evaluates them only through
//! [`ExpressionEvaluator`], so the CEL implementation can be replaced without changing any
//! definition, and no CEL type crosses this module's boundary.
//!
//! Evaluation is deterministic: it reads only the JSON variables it is given, and the standard
//! library it exposes has no clock, randomness or I/O. It is bounded by a source length limit,
//! a comprehension iteration budget and a result size limit.

use std::collections::BTreeMap;
use std::sync::Arc;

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

/// Evaluates expression source over JSON variables.
pub trait ExpressionEvaluator: Send + Sync + std::fmt::Debug {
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

impl ExpressionEvaluator for CelEvaluator {
    fn evaluate(&self, source: &str, variables: &Variables) -> Result<Value, ExpressionError> {
        if source.len() > self.bounds.max_source_bytes {
            return Err(ExpressionError::Bounds(format!(
                "source is {} bytes; the limit is {}",
                source.len(),
                self.bounds.max_source_bytes
            )));
        }
        let program = self
            .env
            .compile(source)
            .map_err(|error| ExpressionError::Parse(error.to_string()))?;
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
