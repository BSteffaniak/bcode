//! TOML, YAML and JSON representations of the canonical definition model.
//!
//! Reading a definition runs in three stages:
//!
//! 1. the text is parsed into a generic tree; syntax errors carry the parser's position;
//! 2. author shorthands are lowered to the canonical shape (see [`lower`]);
//! 3. the tree is deserialized into [`Workflow`]; shape errors carry the field path and, for
//!    TOML, the source position. Fields the model does not know are reported as
//!    `unknown_field` errors rather than silently dropped.
//!
//! Writing serializes the canonical model directly, so converting between formats is lossless:
//! a definition read from any format, written to any other and read back is equal and has the
//! same content hash. TOML has no `null`, so a definition holding `null` inside a schema or
//! plugin configuration cannot be written as TOML.

mod locate;
pub mod lower;

pub use bcode_workflow_models::Format;
use bcode_workflow_models::{Diagnostic, PackageManifest, SourceLocation, Workflow};
use serde::de::DeserializeOwned;
use serde_json::Value;
use thiserror::Error;

use self::locate::Positions;
use self::lower::Lowered;
use crate::expr::ExpressionEvaluator;
use crate::hash::content_hash;
use crate::trigger::TriggerKinds;
use crate::validate;

/// Sources larger than this are refused.
pub const MAX_SOURCE_BYTES: usize = 1024 * 1024;

/// Trees nested deeper than this are refused.
pub const MAX_DEPTH: usize = 64;

/// A definition could not be written in a format.
#[derive(Debug, Error)]
pub enum RepresentationError {
    /// The format cannot represent the definition, or serialization failed.
    #[error("cannot write {format}: {message}")]
    Unrepresentable {
        /// The target format.
        format: Format,
        /// Why.
        message: String,
    },
}

/// A parsed definition and what was found while reading it.
#[derive(Debug, Clone)]
pub struct Document {
    /// The canonical definition.
    pub workflow: Workflow,
    /// The source format, when read from text.
    pub format: Option<Format>,
    /// Findings from reading, such as unknown fields. Errors here make the definition
    /// unrunnable even though it parsed.
    pub diagnostics: Vec<Diagnostic>,
    lowered: Lowered,
    positions: Positions,
}

impl Document {
    /// The definition's content hash.
    #[must_use]
    pub fn hash(&self) -> String {
        content_hash(&serde_json::to_value(&self.workflow).unwrap_or(Value::Null))
    }

    /// Attach source positions to diagnostics about this document's definition, using each
    /// diagnostic's step path and field.
    #[must_use]
    pub fn locate(&self, diagnostics: Vec<Diagnostic>) -> Vec<Diagnostic> {
        diagnostics
            .into_iter()
            .map(|mut diagnostic| {
                if diagnostic.location.is_none() {
                    diagnostic.location = self.position(&diagnostic);
                }
                diagnostic
            })
            .collect()
    }

    fn position(&self, diagnostic: &Diagnostic) -> Option<SourceLocation> {
        let base = match &diagnostic.step {
            Some(step) => Some(self.lowered.steps.get(step)?.clone()),
            None => None,
        };
        let path = match (base, &diagnostic.field) {
            (Some(base), Some(field)) => format!("{base}.{field}"),
            (Some(base), None) => base,
            (None, Some(field)) => field.clone(),
            (None, None) => return None,
        };
        self.positions.find(&path)
    }

    /// Validate the definition and return every finding, reading findings included, with
    /// source positions where known.
    /// Trigger bindings are checked against the built-in trigger kinds.
    #[must_use]
    pub fn validate(&self, expressions: &dyn ExpressionEvaluator) -> Vec<Diagnostic> {
        self.validate_with(expressions, TriggerKinds::builtins())
    }

    /// Validate as [`Self::validate`] does, checking trigger bindings against `triggers`.
    #[must_use]
    pub fn validate_with(
        &self,
        expressions: &dyn ExpressionEvaluator,
        triggers: &TriggerKinds,
    ) -> Vec<Diagnostic> {
        let mut diagnostics = self.diagnostics.clone();
        diagnostics.extend(self.locate(validate::validate_workflow_with(
            &self.workflow,
            expressions,
            triggers,
        )));
        diagnostics
    }
}

fn depth(value: &Value) -> usize {
    let mut deepest = 0;
    let mut stack = vec![(value, 1_usize)];
    while let Some((value, level)) = stack.pop() {
        deepest = deepest.max(level);
        match value {
            Value::Array(items) => stack.extend(items.iter().map(|item| (item, level + 1))),
            Value::Object(entries) => {
                stack.extend(entries.values().map(|item| (item, level + 1)));
            }
            _ => {}
        }
    }
    deepest
}

fn syntax_error(format: Format, message: impl Into<String>) -> Diagnostic {
    Diagnostic::error(
        "syntax_error",
        format!("invalid {format}: {}", message.into()),
    )
}

/// Parse `text` in `format` into a generic tree.
///
/// # Errors
///
/// * The text is too large, does not parse, or nests too deeply.
pub fn read_tree(text: &str, format: Format) -> Result<Value, Diagnostic> {
    if text.len() > MAX_SOURCE_BYTES {
        return Err(Diagnostic::error(
            "source_too_large",
            format!(
                "the source is {} bytes; the limit is {MAX_SOURCE_BYTES}",
                text.len()
            ),
        ));
    }
    let mut tree = match format {
        Format::Toml => toml::from_str::<Value>(text).map_err(|error| {
            let diagnostic = syntax_error(format, error.message().trim());
            match error.span() {
                Some(span) => diagnostic.with_location(SourceLocation::of_offset(text, span.start)),
                None => diagnostic,
            }
        })?,
        Format::Yaml => yaml_serde::from_str::<Value>(text).map_err(|error| {
            let location = error.location();
            let diagnostic = syntax_error(format, error.to_string());
            match location {
                Some(location) => diagnostic.with_location(SourceLocation::new(
                    u32::try_from(location.line()).unwrap_or(u32::MAX),
                    u32::try_from(location.column()).unwrap_or(u32::MAX),
                )),
                None => diagnostic,
            }
        })?,
        Format::Json => serde_json::from_str::<Value>(text).map_err(|error| {
            let diagnostic = syntax_error(format, error.to_string());
            if error.line() == 0 {
                diagnostic
            } else {
                diagnostic.with_location(SourceLocation::new(
                    u32::try_from(error.line()).unwrap_or(u32::MAX),
                    u32::try_from(error.column()).unwrap_or(u32::MAX),
                ))
            }
        })?,
    };
    if depth(&tree) > MAX_DEPTH {
        return Err(Diagnostic::error(
            "too_deep",
            format!("the document nests more than {MAX_DEPTH} levels deep"),
        ));
    }
    lower::normalize(&mut tree);
    Ok(tree)
}

/// Deserialize a lowered tree, reporting the failing field's source path and position.
fn deserialize<T: DeserializeOwned>(
    tree: Value,
    lowered: &Lowered,
    positions: &Positions,
) -> Result<T, Diagnostic> {
    serde_path_to_error::deserialize(tree).map_err(|error| {
        let path = lowered.source_path(&error.path().to_string());
        let message = error.inner().to_string();
        let mut diagnostic = Diagnostic::error("invalid_field", message);
        if path != "." && !path.is_empty() {
            diagnostic = diagnostic.on_field(path.clone());
        }
        match positions.find(&path) {
            Some(location) => diagnostic.with_location(location),
            None => diagnostic,
        }
    })
}

fn build(
    tree: Value,
    format: Option<Format>,
    positions: Positions,
) -> Result<Document, Vec<Diagnostic>> {
    if !tree.is_object() {
        return Err(vec![Diagnostic::error(
            "invalid_field",
            "a definition is a table of fields",
        )]);
    }
    let mut tree = tree;
    let mut lowered = Lowered::default();
    lowered.workflow(&mut tree);
    let workflow: Workflow = match deserialize(tree.clone(), &lowered, &positions) {
        Ok(workflow) => workflow,
        Err(diagnostic) => {
            let mut diagnostics = lowered.diagnostics;
            diagnostics.push(diagnostic);
            return Err(diagnostics);
        }
    };
    let mut diagnostics = std::mem::take(&mut lowered.diagnostics);
    let canonical = serde_json::to_value(&workflow).unwrap_or(Value::Null);
    let mut dropped = Vec::new();
    lower::dropped_fields(&tree, &canonical, "", &mut dropped);
    for path in dropped {
        let source = lowered.source_path(&path);
        let mut diagnostic =
            Diagnostic::error("unknown_field", format!("{source:?} is not a field here"))
                .on_field(source.clone());
        if let Some(location) = positions.find(&source) {
            diagnostic = diagnostic.with_location(location);
        }
        diagnostics.push(diagnostic);
    }
    for diagnostic in &mut diagnostics {
        if diagnostic.location.is_none()
            && let Some(field) = &diagnostic.field
        {
            diagnostic.location = positions.find(field);
        }
    }
    Ok(Document {
        workflow,
        format,
        diagnostics,
        lowered,
        positions,
    })
}

/// Read a definition from `text` in `format`.
///
/// # Errors
///
/// * Diagnostics explaining why no definition could be built: a syntax error, a document
///   that is too large or too deep, or a field of the wrong shape.
pub fn parse(text: &str, format: Format) -> Result<Document, Vec<Diagnostic>> {
    let tree = read_tree(text, format).map_err(|diagnostic| vec![diagnostic])?;
    let positions = match format {
        Format::Toml => Positions::toml(text),
        Format::Yaml | Format::Json => Positions::default(),
    };
    build(tree, Some(format), positions)
}

/// Read a definition from a generic tree, such as one a script runtime exported.
///
/// # Errors
///
/// * As [`parse`], without syntax errors and the size limit.
pub fn parse_value(tree: Value) -> Result<Document, Vec<Diagnostic>> {
    if depth(&tree) > MAX_DEPTH {
        return Err(vec![Diagnostic::error(
            "too_deep",
            format!("the document nests more than {MAX_DEPTH} levels deep"),
        )]);
    }
    let mut tree = tree;
    lower::normalize(&mut tree);
    build(tree, None, Positions::default())
}

/// Write a definition in `format`.
///
/// # Errors
///
/// * [`RepresentationError::Unrepresentable`] when the format cannot hold the definition,
///   such as a `null` inside a schema written as TOML.
pub fn to_string(workflow: &Workflow, format: Format) -> Result<String, RepresentationError> {
    let unrepresentable =
        |message: String| RepresentationError::Unrepresentable { format, message };
    match format {
        Format::Toml => {
            toml::to_string_pretty(workflow).map_err(|error| unrepresentable(error.to_string()))
        }
        Format::Yaml => {
            // Enums are written as single-key maps, the shape every format reads, rather
            // than as YAML tags.
            let mut text = Vec::new();
            yaml_serde::with::singleton_map_recursive::serialize(
                workflow,
                &mut yaml_serde::Serializer::new(&mut text),
            )
            .map_err(|error| unrepresentable(error.to_string()))?;
            String::from_utf8(text).map_err(|error| unrepresentable(error.to_string()))
        }
        Format::Json => serde_json::to_string_pretty(workflow)
            .map(|mut text| {
                text.push('\n');
                text
            })
            .map_err(|error| unrepresentable(error.to_string())),
    }
}

/// Read a package manifest from `text` in `format`.
///
/// Unlike in definitions, unknown fields are ignored without a diagnostic.
///
/// # Errors
///
/// * Diagnostics for a syntax error, a document that is too large or too deep, or a field of
///   the wrong shape.
pub fn parse_manifest(text: &str, format: Format) -> Result<PackageManifest, Vec<Diagnostic>> {
    let tree = read_tree(text, format).map_err(|diagnostic| vec![diagnostic])?;
    let positions = match format {
        Format::Toml => Positions::toml(text),
        Format::Yaml | Format::Json => Positions::default(),
    };
    deserialize(tree, &Lowered::default(), &positions).map_err(|diagnostic| vec![diagnostic])
}

#[cfg(test)]
mod tests;
