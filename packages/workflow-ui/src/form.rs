//! Forms: the schema-driven launch form, gate input and step editing.
//!
//! A form is a list of text fields over BMUX [`TextInputState`]s, with focus kept in a BMUX
//! [`FormState`] and required fields validated by BMUX [`Form`]. Values are parsed per field
//! kind when the form is submitted; a value that does not parse stays in its field with the
//! error beside it, and when the host rejects a submission the error shows under the fields.
//! Either way, the typed text is kept.

use std::cell::RefCell;

use bmux_text_edit::TextEditBuffer;
use bmux_tui_components::form::{Form, FormFieldItem, FormState};
use bmux_tui_components::text_input::{TextInputPolicy, TextInputState};
use serde_json::{Map, Value};

/// What a field's text is parsed as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    /// Taken as typed.
    Text,
    /// A whole number.
    Integer,
    /// A number.
    Number,
    /// `true` or `false` (`yes` and `no` are taken too).
    Boolean,
    /// Any JSON value.
    Json,
}

impl FieldKind {
    fn of_schema(schema: &Value) -> Self {
        match schema.get("type").and_then(Value::as_str) {
            Some("string") => Self::Text,
            Some("integer") => Self::Integer,
            Some("number") => Self::Number,
            Some("boolean") => Self::Boolean,
            _ => Self::Json,
        }
    }

    const fn hint(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Integer => "whole number",
            Self::Number => "number",
            Self::Boolean => "true or false",
            Self::Json => "JSON",
        }
    }
}

/// One field.
#[derive(Debug)]
pub struct Field {
    /// Stable id: the schema property, or a step field id.
    pub id: String,
    /// Label.
    pub label: String,
    /// What it takes.
    pub kind: FieldKind,
    /// It must not be empty.
    pub required: bool,
    /// Help shown under it.
    pub help: String,
    /// The text being edited.
    pub input: RefCell<TextInputState>,
    /// Why the last submission rejected this value.
    pub error: Option<String>,
}

impl Field {
    /// A field with `text` already typed.
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        label: impl Into<String>,
        kind: FieldKind,
        text: &str,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            kind,
            required: false,
            help: kind.hint().to_owned(),
            input: RefCell::new(TextInputState::new(TextEditBuffer::from_text(text))),
            error: None,
        }
    }

    /// The text typed so far.
    #[must_use]
    pub fn text(&self) -> String {
        self.input.borrow().buffer().text().to_owned()
    }

    /// Replace the text.
    pub fn set_text(&self, text: &str) {
        *self.input.borrow_mut() = TextInputState::new(TextEditBuffer::from_text(text));
    }

    fn parse(&self) -> Result<Option<Value>, String> {
        let text = self.text();
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return if self.required {
                Err("required".to_owned())
            } else {
                Ok(None)
            };
        }
        let value = match self.kind {
            FieldKind::Text => Value::String(text),
            FieldKind::Integer => trimmed
                .parse::<i64>()
                .map(Value::from)
                .map_err(|_| format!("{trimmed:?} is not a whole number"))?,
            FieldKind::Number => trimmed
                .parse::<f64>()
                .ok()
                .and_then(serde_json::Number::from_f64)
                .map(Value::Number)
                .ok_or_else(|| format!("{trimmed:?} is not a number"))?,
            FieldKind::Boolean => match trimmed {
                "true" | "yes" => Value::Bool(true),
                "false" | "no" => Value::Bool(false),
                other => return Err(format!("{other:?} is not true or false")),
            },
            FieldKind::Json => {
                serde_json::from_str(trimmed).map_err(|error| format!("not JSON: {error}"))?
            }
        };
        Ok(Some(value))
    }
}

/// How a form's values become one value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// One object with a property per field (fields left empty are omitted).
    Object,
    /// The single field's value itself (`null` when empty).
    Single,
}

/// A form being filled in.
#[derive(Debug)]
pub struct FormModel {
    /// Title.
    pub title: String,
    /// The fields, in order.
    pub fields: Vec<Field>,
    /// How values combine.
    pub shape: Shape,
    /// Focus.
    pub state: FormState,
    /// Why the host rejected the last submission.
    pub error: Option<String>,
    /// A submission is in flight.
    pub submitting: bool,
}

impl FormModel {
    /// A form over `fields`, focusing the first.
    #[must_use]
    pub fn new(title: impl Into<String>, fields: Vec<Field>, shape: Shape) -> Self {
        Self {
            title: title.into(),
            fields,
            shape,
            state: FormState::new(Some(0)),
            error: None,
            submitting: false,
        }
    }

    /// A form for a value matching `schema`: one field per property of an object schema
    /// (required properties marked, defaults prefilled), else a single JSON field.
    #[must_use]
    pub fn from_schema(title: impl Into<String>, schema: Option<&Value>) -> Self {
        let object = schema
            .filter(|schema| schema.get("type").and_then(Value::as_str) == Some("object"))
            .and_then(|schema| {
                let properties = schema.get("properties")?.as_object()?;
                Some((schema, properties))
            });
        let Some((schema, properties)) = object else {
            let text = schema
                .and_then(|s| s.get("default"))
                .map_or_default(ToString::to_string);
            let field = Field::new("value", "Value", FieldKind::Json, &text);
            return Self::new(title, vec![field], Shape::Single);
        };
        let required: Vec<&str> = schema
            .get("required")
            .and_then(Value::as_array)
            .map_or_default(|list| list.iter().filter_map(Value::as_str).collect());
        let fields = properties
            .iter()
            .map(|(name, property)| {
                let kind = FieldKind::of_schema(property);
                let default = property
                    .get("default")
                    .map_or_else(String::new, |d| match d {
                        // A JSON field takes JSON, where a text has quotes.
                        Value::String(text) if kind != FieldKind::Json => text.clone(),
                        other => other.to_string(),
                    });
                let mut field = Field::new(name.clone(), name.clone(), kind, &default);
                field.required = required.contains(&name.as_str());
                if let Some(description) = property.get("description").and_then(Value::as_str) {
                    field.help = format!("{description} ({})", kind.hint());
                }
                field
            })
            .collect();
        Self::new(title, fields, Shape::Object)
    }

    /// The text policy every field edits with.
    #[must_use]
    pub const fn policy() -> TextInputPolicy {
        TextInputPolicy::chat_composer()
    }

    /// The focused field.
    #[must_use]
    pub fn focused(&self) -> Option<&Field> {
        self.state
            .focused()
            .and_then(|index| self.fields.get(index))
    }

    /// Move focus forward (or back), wrapping.
    pub fn move_focus(&mut self, forward: bool) {
        let count = self.fields.len();
        if count == 0 {
            return;
        }
        let current = self.state.focused().unwrap_or(0);
        let next = if forward {
            (current + 1) % count
        } else {
            (current + count - 1) % count
        };
        self.state.set_focused(Some(next));
    }

    /// Parse every field: the combined value, or `None` with each bad field's error set (the
    /// text stays as typed).
    pub fn value(&mut self) -> Option<Value> {
        let texts: Vec<String> = self.fields.iter().map(Field::text).collect();
        let items: Vec<FormFieldItem> = self
            .fields
            .iter()
            .map(|f| FormFieldItem::new(f.id.clone()).required(f.required))
            .collect();
        let values: Vec<Option<&str>> = texts.iter().map(|t| Some(t.as_str())).collect();
        let missing = Form::new(&items, &values).validate();
        let mut parsed = Vec::with_capacity(self.fields.len());
        let mut ok = true;
        for (index, field) in self.fields.iter_mut().enumerate() {
            let result = if missing.contains(&index) {
                Err("required".to_owned())
            } else {
                field.parse()
            };
            match result {
                Ok(value) => {
                    field.error = None;
                    parsed.push(value);
                }
                Err(error) => {
                    field.error = Some(error);
                    ok = false;
                    parsed.push(None);
                }
            }
        }
        if !ok {
            if let Some(first) = self.fields.iter().position(|f| f.error.is_some()) {
                self.state.set_focused(Some(first));
            }
            return None;
        }
        Some(match self.shape {
            Shape::Single => parsed.into_iter().next().flatten().unwrap_or(Value::Null),
            Shape::Object => Value::Object(
                self.fields
                    .iter()
                    .zip(parsed)
                    .filter_map(|(field, value)| Some((field.id.clone(), value?)))
                    .collect::<Map<String, Value>>(),
            ),
        })
    }

    /// The raw texts by field id (for forms whose values are not JSON).
    #[must_use]
    pub fn texts(&self) -> Vec<(String, String)> {
        self.fields
            .iter()
            .map(|field| (field.id.clone(), field.text()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn schema() -> Value {
        json!({
            "type": "object",
            "required": ["branch"],
            "properties": {
                "branch": {"type": "string", "description": "branch to ship"},
                "count": {"type": "integer", "default": 2},
                "dry": {"type": "boolean"}
            }
        })
    }

    #[test]
    fn object_schemas_become_one_field_per_property_with_defaults() {
        let form = FormModel::from_schema("Launch", Some(&schema()));
        let ids: Vec<&str> = form.fields.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, ["branch", "count", "dry"]);
        assert!(form.fields[0].required);
        assert_eq!(form.fields[1].text(), "2");
    }

    #[test]
    fn a_text_default_is_a_value_its_field_accepts() {
        let schema = json!({
            "type": "object",
            "properties": {
                "any": {"default": "all \"of\" it"},
                "name": {"type": "string", "default": "main"},
                "limit": {"type": ["string", "null"], "default": "none"}
            }
        });
        let mut form = FormModel::from_schema("Launch", Some(&schema));
        assert_eq!(
            form.value(),
            Some(json!({"any": "all \"of\" it", "name": "main", "limit": "none"}))
        );
    }

    #[test]
    fn rejected_values_stay_typed_with_their_errors() {
        let mut form = FormModel::from_schema("Launch", Some(&schema()));
        form.fields[1].set_text("many");
        assert_eq!(form.value(), None);
        assert_eq!(form.fields[0].error.as_deref(), Some("required"));
        assert!(form.fields[1].error.is_some());
        assert_eq!(form.fields[1].text(), "many");
        assert_eq!(form.state.focused(), Some(0));

        form.fields[0].set_text("main");
        form.fields[1].set_text("3");
        form.fields[2].set_text("true");
        assert_eq!(
            form.value(),
            Some(json!({"branch": "main", "count": 3, "dry": true}))
        );
        assert!(form.fields.iter().all(|f| f.error.is_none()));
    }

    #[test]
    fn without_an_object_schema_the_form_takes_one_json_value() {
        let mut form = FormModel::from_schema("Input", None);
        assert_eq!(form.shape, Shape::Single);
        form.fields[0].set_text("{\"ok\": [1, 2]}");
        assert_eq!(form.value(), Some(json!({"ok": [1, 2]})));
        form.fields[0].set_text("{oops");
        assert_eq!(form.value(), None);
        assert_eq!(form.fields[0].text(), "{oops");
    }
}
