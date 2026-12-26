#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Portable JSON Schema normalization for model-provider output contracts.

mod object_maps;
mod optional_properties;
mod references;
mod traversal;
pub use object_maps::ObjectMapEncoding;
pub use optional_properties::{has_optional_properties, omit_null_optional_properties};
pub use references::inline_local_references;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::fmt;

/// Policy for object properties in a provider JSON Schema dialect.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObjectPropertyPolicy {
    /// Preserve the source schema's object-property declarations.
    #[default]
    Preserve,
    /// Require every declared property and reject undeclared properties, letting each optional
    /// source property that does not already accept `null` also accept `null`.
    ///
    /// Dialects with this policy cannot express an omitted property, so `null` stands for one;
    /// [`omit_null_optional_properties`] restores the canonical value. Annotations
    /// (`description`, `title`, `$comment`) stay on the property so models still see them.
    RequireAllAndClose,
}

/// Policy for a JSON Schema keyword unsupported by a provider dialect.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnsupportedKeywordPolicy {
    /// Reject schemas containing the keyword.
    #[default]
    Reject,
    /// Remove the keyword while preserving the remaining structural schema.
    Remove,
}

/// Policy for siblings of a JSON Schema `$ref`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReferenceSiblingPolicy {
    /// Preserve all siblings allowed by general JSON Schema.
    #[default]
    Preserve,
    /// Remove `description`, `title`, `$comment`, `deprecated`, `examples` and `default`
    /// siblings, and reject any other sibling.
    RemoveAnnotationsRejectSemantic,
}

/// Policy for `oneOf` unions in a provider dialect.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OneOfPolicy {
    /// Preserve general JSON Schema `oneOf` unions.
    #[default]
    Preserve,
    /// Replace a `oneOf` with an `enum` of its branches' `const` values. Each branch must have a
    /// `const` and may otherwise hold only `type`, `description`, `title` and `$comment`, which
    /// are discarded; any other `oneOf` array is rejected.
    CollapseAnnotatedConstants,
}

/// Declarative provider JSON Schema dialect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaDialect {
    /// Object-property normalization policy.
    pub object_properties: ObjectPropertyPolicy,
    /// Unsupported keywords and how each should be handled.
    #[serde(default)]
    pub unsupported_keywords: std::collections::BTreeMap<String, UnsupportedKeywordPolicy>,
    /// Format annotations unsupported by a provider. Matching annotations are removed;
    /// structural types and bounds remain unchanged.
    #[serde(default)]
    pub unsupported_formats: BTreeSet<String>,
    /// Accepted `minItems` values. Empty means every value is accepted.
    #[serde(default)]
    pub accepted_min_items: BTreeSet<u64>,
    /// Policy for `oneOf` unions.
    #[serde(default)]
    pub one_of: OneOfPolicy,
    /// Policy for keywords adjacent to a `$ref`.
    #[serde(default)]
    pub reference_siblings: ReferenceSiblingPolicy,
    /// Reject object schemas that constrain no type: no `type`, `enum`, `const`, `$ref` or
    /// applicator union. Strict dialects such as `OpenAI`'s cannot express an unconstrained
    /// value (for example `{"description": "Any input."}`), so such a schema is not portable.
    #[serde(default)]
    pub require_typed_schemas: bool,
    /// Reject references outside the current schema document.
    #[serde(default = "default_true")]
    pub reject_external_references: bool,
    /// Reject reference cycles in the schema graph.
    #[serde(default = "default_true")]
    pub reject_recursive_references: bool,
}

const fn default_true() -> bool {
    true
}

impl Default for SchemaDialect {
    fn default() -> Self {
        Self {
            object_properties: ObjectPropertyPolicy::Preserve,
            unsupported_keywords: std::collections::BTreeMap::new(),
            unsupported_formats: BTreeSet::new(),
            accepted_min_items: BTreeSet::new(),
            one_of: OneOfPolicy::Preserve,
            reference_siblings: ReferenceSiblingPolicy::Preserve,
            require_typed_schemas: false,
            reject_external_references: true,
            reject_recursive_references: true,
        }
    }
}

/// Failure to represent a portable schema in a provider dialect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaPortabilityError {
    path: String,
    message: String,
}

impl SchemaPortabilityError {
    /// Create a portability failure at the JSON pointer `path`.
    #[must_use]
    pub fn new(path: &str, message: impl Into<String>) -> Self {
        Self {
            path: path.to_string(),
            message: message.into(),
        }
    }

    /// JSON pointer identifying the rejected location.
    ///
    /// Errors from [`ObjectMapEncoding::decode`] point into the value being decoded, not the
    /// schema. [`inline_local_references`] reports only the empty pointer, `/$ref` or `/$schema`,
    /// wherever in the schema it failed. [`normalize`] points into the schema as rewritten, so
    /// under [`ObjectPropertyPolicy::RequireAllAndClose`] a pointer can contain an `anyOf/0`
    /// that the source lacks.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Provider-portability failure description.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for SchemaPortabilityError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "schema at {}: {}", self.path, self.message)
    }
}

impl std::error::Error for SchemaPortabilityError {}

/// Normalize a JSON Schema into the declared provider dialect.
///
/// # Errors
///
/// Returns an error for rejected keywords, unsupported `minItems` values, missing local
/// reference targets, unsupported source dialects, nested dialect declarations, or non-schema
/// values in schema positions. Depending on `dialect`, it also returns an error for external
/// references, recursive local references, untyped schemas, `oneOf` unions that cannot be
/// collapsed, semantic `$ref` siblings, and dynamic maps (an object-valued
/// `additionalProperties`) in objects that must be closed.
/// Source dialects supported: draft-07, 2019-09 and 2020-12 (default when `$schema` is absent).
/// Unknown extension keywords are preserved as opaque data; this is not a metaschema validator.
/// Under 2020-12 they include `definitions`, whose schemas are returned unnormalized even where a
/// `$ref` uses them.
pub fn normalize(schema: &Value, dialect: &SchemaDialect) -> Result<Value, SchemaPortabilityError> {
    let mut normalized = schema.clone();
    let draft = traversal::Draft::from_schema(schema)?;
    normalize_value(&mut normalized, dialect, "", draft)?;
    validate_references(&normalized, dialect)?;
    Ok(normalized)
}

fn normalize_value(
    value: &mut Value,
    dialect: &SchemaDialect,
    path: &str,
    draft: traversal::Draft,
) -> Result<(), SchemaPortabilityError> {
    if value.get("$schema").is_some() && !path.is_empty() {
        return Err(SchemaPortabilityError::new(
            path,
            "nested dialect declarations are unsupported",
        ));
    }
    if let Value::Object(object) = value {
        normalize_object(object, dialect, path)?;
    } else if !value.is_boolean() {
        return Err(SchemaPortabilityError::new(
            path,
            "expected an object or boolean schema",
        ));
    }
    for child_path in traversal::children(value, draft) {
        normalize_value(
            value
                .pointer_mut(&child_path)
                .expect("traversal pointer exists"),
            dialect,
            &format!("{path}{child_path}"),
            draft,
        )?;
    }
    Ok(())
}

fn normalize_object(
    object: &mut Map<String, Value>,
    dialect: &SchemaDialect,
    path: &str,
) -> Result<(), SchemaPortabilityError> {
    if object
        .get("format")
        .and_then(Value::as_str)
        .is_some_and(|format| dialect.unsupported_formats.contains(format))
    {
        object.remove("format");
    }
    collapse_annotated_constant_one_of(object, dialect, path)?;
    normalize_reference_siblings(object, dialect, path)?;
    if dialect.require_typed_schemas && !constrains_type(object) {
        return Err(SchemaPortabilityError::new(
            path,
            "schema must declare a type; unconstrained values are unsupported by this dialect",
        ));
    }
    for (keyword, policy) in &dialect.unsupported_keywords {
        if object.contains_key(keyword) {
            match policy {
                UnsupportedKeywordPolicy::Reject => {
                    return Err(SchemaPortabilityError::new(
                        &join_pointer(path, keyword),
                        format!("keyword `{keyword}` is unsupported by this dialect"),
                    ));
                }
                UnsupportedKeywordPolicy::Remove => {
                    object.remove(keyword);
                }
            }
        }
    }
    if !dialect.accepted_min_items.is_empty()
        && let Some(min_items) = object.get("minItems")
    {
        let accepted = min_items
            .as_u64()
            .is_some_and(|value| dialect.accepted_min_items.contains(&value));
        if !accepted {
            return Err(SchemaPortabilityError::new(
                &join_pointer(path, "minItems"),
                "minItems value is unsupported by this dialect",
            ));
        }
    }
    if matches!(
        dialect.object_properties,
        ObjectPropertyPolicy::RequireAllAndClose
    ) && is_object_schema(object)
    {
        if object
            .get("additionalProperties")
            .is_some_and(Value::is_object)
        {
            return Err(SchemaPortabilityError::new(
                &join_pointer(path, "additionalProperties"),
                "dynamic map cannot be closed without changing its meaning; use a reversible wire encoding",
            ));
        }
        object.insert("additionalProperties".to_string(), Value::Bool(false));
        let source_required = optional_properties::required_names(object)
            .into_iter()
            .map(str::to_owned)
            .collect::<BTreeSet<_>>();
        let properties = object
            .entry("properties".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(properties) = properties.as_object_mut() {
            for (key, property) in properties.iter_mut() {
                if !source_required.contains(key)
                    && !optional_properties::schema_allows_null(property)
                {
                    *property = nullable_property(std::mem::take(property));
                }
            }
        }
        let required = properties
            .as_object()
            .map(|properties| properties.keys().cloned().map(Value::String).collect())
            .unwrap_or_default();
        object.insert("required".to_string(), Value::Array(required));
    }
    Ok(())
}

/// Wrap a property schema so it also accepts `null`, keeping its annotations on the wrapper.
fn nullable_property(property: Value) -> Value {
    let mut wrapper = Map::new();
    let branch = match property {
        Value::Object(mut object) => {
            for annotation in ["description", "title", "$comment"] {
                if let Some(value) = object.remove(annotation) {
                    wrapper.insert(annotation.to_owned(), value);
                }
            }
            Value::Object(object)
        }
        other => other,
    };
    wrapper.insert(
        "anyOf".to_owned(),
        Value::Array(vec![branch, serde_json::json!({"type": "null"})]),
    );
    Value::Object(wrapper)
}

fn collapse_annotated_constant_one_of(
    object: &mut Map<String, Value>,
    dialect: &SchemaDialect,
    path: &str,
) -> Result<(), SchemaPortabilityError> {
    if dialect.one_of == OneOfPolicy::Preserve {
        return Ok(());
    }
    let Some(branches) = object.get("oneOf").and_then(Value::as_array) else {
        return Ok(());
    };
    let mut values = Vec::with_capacity(branches.len());
    for (index, branch) in branches.iter().enumerate() {
        let Some(branch) = branch.as_object() else {
            return Err(SchemaPortabilityError::new(
                &join_pointer(&join_pointer(path, "oneOf"), &index.to_string()),
                "oneOf branch is not an annotated constant",
            ));
        };
        if branch.keys().any(|key| {
            !matches!(
                key.as_str(),
                "const" | "type" | "description" | "title" | "$comment"
            )
        }) {
            return Err(SchemaPortabilityError::new(
                &join_pointer(&join_pointer(path, "oneOf"), &index.to_string()),
                "oneOf branch contains semantics that cannot be collapsed to enum",
            ));
        }
        let value = branch.get("const").ok_or_else(|| {
            SchemaPortabilityError::new(
                &join_pointer(&join_pointer(path, "oneOf"), &index.to_string()),
                "oneOf branch is missing const",
            )
        })?;
        values.push(value.clone());
    }
    object.remove("oneOf");
    object.insert("enum".to_owned(), Value::Array(values));
    Ok(())
}

fn normalize_reference_siblings(
    object: &mut Map<String, Value>,
    dialect: &SchemaDialect,
    path: &str,
) -> Result<(), SchemaPortabilityError> {
    if !object.contains_key("$ref")
        || dialect.reference_siblings == ReferenceSiblingPolicy::Preserve
    {
        return Ok(());
    }
    for annotation in [
        "description",
        "title",
        "$comment",
        "deprecated",
        "examples",
        "default",
    ] {
        object.remove(annotation);
    }
    if let Some(sibling) = object.keys().find(|key| key.as_str() != "$ref") {
        return Err(SchemaPortabilityError::new(
            &join_pointer(path, sibling),
            format!("semantic keyword `{sibling}` cannot accompany `$ref` in this dialect"),
        ));
    }
    Ok(())
}

/// Whether an object schema constrains its value's type by any means a typed dialect accepts.
fn constrains_type(object: &Map<String, Value>) -> bool {
    ["type", "enum", "const", "$ref", "anyOf", "oneOf", "allOf"]
        .into_iter()
        .any(|keyword| object.contains_key(keyword))
}

fn is_object_schema(object: &Map<String, Value>) -> bool {
    object.get("type").and_then(Value::as_str) == Some("object")
        || object.contains_key("properties")
}

fn validate_references(
    schema: &Value,
    dialect: &SchemaDialect,
) -> Result<(), SchemaPortabilityError> {
    let mut stack = Vec::new();
    walk_references(schema, schema, dialect, "", &mut stack)
}

fn walk_references(
    root: &Value,
    value: &Value,
    dialect: &SchemaDialect,
    path: &str,
    stack: &mut Vec<String>,
) -> Result<(), SchemaPortabilityError> {
    if let Value::Object(object) = value {
        if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
            if reference.starts_with('#') {
                let target_pointer = reference.strip_prefix('#').unwrap_or_default();
                let target = root.pointer(target_pointer).ok_or_else(|| {
                    SchemaPortabilityError::new(
                        &join_pointer(path, "$ref"),
                        format!("local reference `{reference}` does not exist"),
                    )
                })?;
                if dialect.reject_recursive_references {
                    if stack.iter().any(|seen| seen == reference) {
                        return Err(SchemaPortabilityError::new(
                            &join_pointer(path, "$ref"),
                            format!("recursive reference `{reference}` is unsupported"),
                        ));
                    }
                    stack.push(reference.to_string());
                    walk_references(root, target, dialect, target_pointer, stack)?;
                    stack.pop();
                }
            } else if dialect.reject_external_references {
                return Err(SchemaPortabilityError::new(
                    &join_pointer(path, "$ref"),
                    "external references are unsupported by this dialect",
                ));
            }
        }
        let draft = traversal::Draft::from_schema(root)?;
        for child_path in traversal::children(value, draft) {
            walk_references(
                root,
                value
                    .pointer(&child_path)
                    .expect("traversal pointer exists"),
                dialect,
                &format!("{path}{child_path}"),
                stack,
            )?;
        }
    }
    Ok(())
}

fn join_pointer(path: &str, segment: &str) -> String {
    let escaped = segment.replace('~', "~0").replace('/', "~1");
    format!("{path}/{escaped}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn restrictive_dialect() -> SchemaDialect {
        SchemaDialect {
            object_properties: ObjectPropertyPolicy::RequireAllAndClose,
            unsupported_keywords: BTreeMap::from([
                ("minimum".to_string(), UnsupportedKeywordPolicy::Remove),
                ("maxLength".to_string(), UnsupportedKeywordPolicy::Reject),
            ]),
            accepted_min_items: BTreeSet::from([0, 1]),
            ..SchemaDialect::default()
        }
    }

    #[test]
    fn literals_and_extensions_do_not_participate_in_reference_validation() {
        for keyword in ["const", "enum", "default", "examples", "x-extension"] {
            let schema = serde_json::json!({keyword: {"$ref":"https://example.invalid/schema", "properties":{"type":{"type":"object"}}}});
            assert_eq!(
                normalize(&schema, &SchemaDialect::default()).unwrap(),
                schema
            );
        }
        let schema = serde_json::json!({"properties":{"$ref":{"type":"string"},"a/b~c":{"$ref":"#/missing"}}});
        assert_eq!(
            normalize(&schema, &SchemaDialect::default())
                .unwrap_err()
                .path(),
            "/properties/a~1b~0c/$ref"
        );
    }

    #[test]
    fn source_drafts_control_subschema_positions() {
        let literal = serde_json::json!({"$ref":"https://example.invalid/schema"});
        let seven = "http://json-schema.org/draft-07/schema#";
        let nineteen = "https://json-schema.org/draft/2019-09/schema";
        let twenty = "https://json-schema.org/draft/2020-12/schema";
        for draft in [seven, nineteen, twenty] {
            for (keyword, active) in [
                ("definitions", draft != twenty),
                ("dependencies", draft != twenty),
                ("$defs", draft != seven),
                ("dependentSchemas", draft != seven),
            ] {
                let schema = serde_json::json!({"$schema":draft, keyword:{"field":literal}});
                assert_eq!(
                    normalize(&schema, &SchemaDialect::default()).is_err(),
                    active,
                    "{draft} {keyword}"
                );
            }
            let dependencies =
                serde_json::json!({"$schema":draft,"dependencies":{"field":["properties","$ref"]}});
            assert!(normalize(&dependencies, &SchemaDialect::default()).is_ok());
            let tuple = serde_json::json!({"$schema":draft,"items":[true, {"type":"object"}]});
            assert_eq!(
                normalize(&tuple, &restrictive_dialect()).is_ok(),
                draft != twenty
            );
            let content = serde_json::json!({"$schema":draft,"contentSchema":literal});
            assert_eq!(
                normalize(&content, &SchemaDialect::default()).is_err(),
                draft != seven
            );
        }
        assert!(
            normalize(
                &serde_json::json!({"$schema":"https://example.invalid/custom"}),
                &SchemaDialect::default()
            )
            .is_err()
        );
        assert!(
            normalize(
                &serde_json::json!({"properties":{"x":{"$schema":seven}}}),
                &SchemaDialect::default()
            )
            .is_err()
        );
    }

    #[test]
    fn all_applicator_shapes_share_normalization() {
        for keyword in [
            "items",
            "contains",
            "additionalProperties",
            "propertyNames",
            "not",
            "if",
            "then",
            "else",
            "unevaluatedItems",
            "unevaluatedProperties",
            "contentSchema",
        ] {
            let schema = serde_json::json!({keyword:{"type":"object","properties":{"type":{"type":"string"}}}});
            let normalized = normalize(&schema, &restrictive_dialect()).unwrap();
            assert_eq!(normalized[keyword]["required"], serde_json::json!(["type"]));
        }
        for keyword in ["allOf", "anyOf", "oneOf", "prefixItems"] {
            let schema = serde_json::json!({keyword:[true,{"type":"object"}]});
            let normalized = normalize(&schema, &restrictive_dialect()).unwrap();
            assert_eq!(normalized[keyword][0], true);
            assert_eq!(normalized[keyword][1]["additionalProperties"], false);
        }
    }

    #[test]
    fn property_names_and_literal_objects_are_not_schemas() {
        let literal = serde_json::json!({"properties": {"type": "object"}});
        let schema = serde_json::json!({
            "type": "object", "required": ["properties", "type", "example"], "properties": {
                "properties": {"type": "array", "description": "attributes", "items": {"type": "string"}},
                "type": {"type": "string"},
                "example": {"type": "object", "const": literal}
            }
        });
        let normalized = normalize(&schema, &restrictive_dialect()).unwrap();
        assert_eq!(normalized["properties"].as_object().unwrap().len(), 3);
        assert_eq!(
            normalized["properties"]["properties"],
            schema["properties"]["properties"]
        );
        assert_eq!(normalized["properties"]["example"]["const"], literal);
    }

    #[test]
    fn normalizes_nested_objects_and_removes_declared_keywords() {
        let normalized = normalize(
            &serde_json::json!({
                "type": "object",
                "properties": {
                    "count": {"type": "integer", "minimum": 0},
                    "child": {
                        "type": "object",
                        "properties": {"name": {"type": "string"}}
                    }
                }
            }),
            &restrictive_dialect(),
        )
        .expect("schema should normalize");

        assert_eq!(normalized["additionalProperties"], false);
        assert_eq!(
            normalized["required"],
            serde_json::json!(["child", "count"])
        );
        assert!(
            normalized
                .pointer("/properties/count/anyOf/0/minimum")
                .is_none()
        );
        assert_eq!(
            normalized.pointer("/properties/child/anyOf/1"),
            Some(&serde_json::json!({"type": "null"}))
        );
        assert_eq!(
            normalized.pointer("/properties/child/anyOf/0/required"),
            Some(&serde_json::json!(["name"]))
        );
    }

    #[test]
    fn collapses_annotated_constant_one_of_and_rejects_semantic_branches() {
        let dialect = SchemaDialect {
            one_of: OneOfPolicy::CollapseAnnotatedConstants,
            ..SchemaDialect::default()
        };
        let normalized = normalize(
            &serde_json::json!({
                "oneOf": [
                    {"type": "string", "const": "high", "description": "High confidence"},
                    {"type": "string", "const": "low", "description": "Low confidence"}
                ]
            }),
            &dialect,
        )
        .expect("annotated constants should collapse");
        assert_eq!(normalized, serde_json::json!({"enum": ["high", "low"]}));

        let error = normalize(
            &serde_json::json!({
                "oneOf": [
                    {"type": "object", "properties": {"left": {"type": "string"}}},
                    {"type": "object", "properties": {"right": {"type": "string"}}}
                ]
            }),
            &dialect,
        )
        .expect_err("semantic unions must not be silently collapsed");
        assert_eq!(error.path(), "/oneOf/0");
    }

    #[test]
    fn removes_reference_annotations_and_rejects_semantic_siblings_when_required() {
        let dialect = SchemaDialect {
            reference_siblings: ReferenceSiblingPolicy::RemoveAnnotationsRejectSemantic,
            ..SchemaDialect::default()
        };
        let normalized = normalize(
            &serde_json::json!({
                "$defs": {"confidence": {"type": "string"}},
                "type": "object",
                "properties": {
                    "confidence": {
                        "$ref": "#/$defs/confidence",
                        "description": "Model-reported confidence",
                        "default": "none"
                    }
                }
            }),
            &dialect,
        )
        .expect("annotation-only siblings should be removed");
        assert_eq!(
            normalized.pointer("/properties/confidence"),
            Some(&serde_json::json!({"$ref": "#/$defs/confidence"}))
        );

        let error = normalize(
            &serde_json::json!({
                "$defs": {"confidence": {"type": "string"}},
                "type": "object",
                "properties": {
                    "confidence": {
                        "$ref": "#/$defs/confidence",
                        "minLength": 1
                    }
                }
            }),
            &dialect,
        )
        .expect_err("semantic siblings must not be silently discarded");
        assert_eq!(error.path(), "/properties/confidence/minLength");
    }

    #[test]
    fn rejects_unsupported_keywords_and_min_items_values() {
        let error = normalize(
            &serde_json::json!({"type": "string", "maxLength": 8}),
            &restrictive_dialect(),
        )
        .expect_err("maxLength should be rejected");
        assert_eq!(error.path(), "/maxLength");

        let error = normalize(
            &serde_json::json!({"type": "array", "minItems": 2}),
            &restrictive_dialect(),
        )
        .expect_err("minItems=2 should be rejected");
        assert_eq!(error.path(), "/minItems");
    }

    #[test]
    fn accepts_internal_references_and_rejects_external_or_recursive_references() {
        normalize(
            &serde_json::json!({
                "$defs": {"item": {"type": "string"}},
                "type": "array",
                "items": {"$ref": "#/$defs/item"}
            }),
            &SchemaDialect::default(),
        )
        .expect("acyclic internal reference should pass");

        let external = normalize(
            &serde_json::json!({"$ref": "https://example.com/schema.json"}),
            &SchemaDialect::default(),
        )
        .expect_err("external reference should fail");
        assert_eq!(external.path(), "/$ref");

        let recursive = normalize(
            &serde_json::json!({
                "$defs": {"node": {"$ref": "#/$defs/node"}},
                "$ref": "#/$defs/node"
            }),
            &SchemaDialect::default(),
        )
        .expect_err("recursive reference should fail");
        assert!(recursive.message().contains("recursive"));
    }

    #[test]
    fn typed_dialects_reject_unconstrained_schemas_at_their_location() {
        let dialect = SchemaDialect {
            object_properties: ObjectPropertyPolicy::RequireAllAndClose,
            require_typed_schemas: true,
            ..SchemaDialect::default()
        };
        for input in [
            serde_json::json!({"description": "Run input."}),
            serde_json::json!({}),
        ] {
            let schema = serde_json::json!({
                "type": "object",
                "properties": {"name": {"type": "string"}, "input": input},
                "additionalProperties": false,
            });
            let error = normalize(&schema, &dialect).unwrap_err();
            assert!(error.path().starts_with("/properties/input"), "{error}");
            // Without the requirement the schema keeps normalizing as before.
            assert!(normalize(&schema, &SchemaDialect::default()).is_ok());
        }
        for typed in [
            serde_json::json!({"type": "string"}),
            serde_json::json!({"enum": ["a", "b"]}),
            serde_json::json!({"anyOf": [{"type": "string"}, {"type": "integer"}]}),
            serde_json::json!({"$ref": "#/$defs/Name"}),
        ] {
            let schema = serde_json::json!({
                "type": "object",
                "properties": {"value": typed},
                "$defs": {"Name": {"type": "string"}},
            });
            assert!(normalize(&schema, &dialect).is_ok(), "{schema}");
        }
    }

    #[test]
    fn closed_objects_require_every_property_and_let_optionals_be_null() {
        let schema = serde_json::json!({
            "type": "object",
            "required": ["name"],
            "properties": {
                "name": {"type": "string"},
                "branch": {"type": "string", "description": "Existing branch"},
                "note": {"type": ["string", "null"]},
                "target": {"$ref": "#/$defs/Target"}
            },
            "$defs": {"Target": {"type": "object", "properties": {"path": {"type": "string"}}}}
        });
        let dialect = SchemaDialect {
            object_properties: ObjectPropertyPolicy::RequireAllAndClose,
            ..SchemaDialect::default()
        };

        let wire = normalize(&schema, &dialect).expect("wire schema");

        assert_eq!(
            wire["required"],
            serde_json::json!(["branch", "name", "note", "target"])
        );
        assert_eq!(wire["additionalProperties"], false);
        assert_eq!(
            wire["properties"]["name"],
            serde_json::json!({"type": "string"})
        );
        assert_eq!(
            wire["properties"]["branch"],
            serde_json::json!({
                "description": "Existing branch",
                "anyOf": [{"type": "string"}, {"type": "null"}]
            })
        );
        assert_eq!(wire["properties"]["note"], schema["properties"]["note"]);
        assert_eq!(
            wire["properties"]["target"],
            serde_json::json!({"anyOf": [{"$ref": "#/$defs/Target"}, {"type": "null"}]})
        );
        assert_eq!(
            wire["$defs"]["Target"]["properties"]["path"],
            serde_json::json!({"anyOf": [{"type": "string"}, {"type": "null"}]})
        );
    }
}
