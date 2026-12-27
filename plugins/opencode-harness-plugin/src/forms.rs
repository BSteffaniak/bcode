//! `OpenCode`'s questions: a form with one or more fields, asked one field after another.
use bcode_harness_models::{HarnessChoice, HarnessResponseValue, MAX_HARNESS_ITEMS};
use serde_json::{Map, Value};

/// One question of a form.
#[derive(Debug)]
struct Field {
    key: String,
    prompt: String,
    /// Label, value and description of each offered answer.
    options: Vec<(String, String, Option<String>)>,
    several: bool,
    free_text: bool,
}

/// A form that is being answered.
#[derive(Debug)]
pub struct Form {
    /// `OpenCode`'s ID of the form.
    pub id: String,
    /// Session that asks: the conversation's own, or one of its subagents.
    pub session: String,
    fields: Vec<Field>,
    answers: Map<String, Value>,
}

/// What an answer led to.
#[derive(Debug, PartialEq, Eq)]
pub enum Answered {
    /// Another field waits for an answer.
    More,
    /// Everything is answered: the reply for `OpenCode`.
    Complete(Value),
    /// The answer does not fit the field, which still waits.
    Unfit,
}

impl Form {
    /// Read the form of a `form.created` event. `None` for one that Bcode cannot ask as it is
    /// meant, such as one with conditions or numbers.
    #[must_use]
    pub fn read(form: &Value) -> Option<Self> {
        let fields: Vec<Field> = form["fields"]
            .as_array()?
            .iter()
            .map(Field::read)
            .collect::<Option<_>>()?;
        (!fields.is_empty() && fields.len() <= MAX_HARNESS_ITEMS).then_some(())?;
        Some(Self {
            id: form["id"].as_str()?.to_owned(),
            session: form["sessionID"].as_str()?.to_owned(),
            fields,
            answers: Map::new(),
        })
    }

    /// Position of the field that waits for an answer.
    #[must_use]
    pub fn position(&self) -> usize {
        self.answers.len()
    }

    /// The question of the field that waits.
    #[must_use]
    pub fn prompt(&self) -> String {
        let field = &self.fields[self.position()];
        if field.several {
            format!(
                "{}\n(Several answers are possible, separated by commas.)",
                field.prompt
            )
        } else {
            field.prompt.clone()
        }
    }

    /// The offered answers of the field that waits.
    #[must_use]
    pub fn choices(&self) -> Vec<HarnessChoice> {
        self.fields[self.position()]
            .options
            .iter()
            .enumerate()
            .map(|(index, (label, _, description))| HarnessChoice {
                choice_id: format!("option-{index}"),
                label: label.clone(),
                description: description.clone(),
            })
            .collect()
    }

    /// Take the user's answer to the field that waits.
    pub fn answer(&mut self, answer: &HarnessResponseValue) -> Answered {
        let HarnessResponseValue::Answer { choice_id, text } = answer else {
            return Answered::Unfit;
        };
        let field = &self.fields[self.position()];
        let value = choice_id.as_ref().map_or_else(
            || field.read_text(text),
            |choice| {
                choice
                    .strip_prefix("option-")
                    .and_then(|index| index.parse::<usize>().ok())
                    .and_then(|index| field.options.get(index))
                    .map(|(_, value, _)| field.value(vec![value.clone()]))
            },
        );
        let Some(value) = value else {
            return Answered::Unfit;
        };
        self.answers.insert(field.key.clone(), value);
        if self.answers.len() < self.fields.len() {
            Answered::More
        } else {
            Answered::Complete(Value::Object(self.answers.clone()))
        }
    }
}

impl Field {
    fn read(field: &Value) -> Option<Self> {
        let several = match field["type"].as_str()? {
            "string" => false,
            "multiselect" => true,
            _ => return None,
        };
        if field.get("when").is_some() || field["hidden"] == true || field.get("format").is_some() {
            return None;
        }
        let text = |value: &Value| {
            value
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        };
        let options: Vec<_> = field["options"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|option| {
                let value = option["value"].as_str()?.to_owned();
                let label = text(&option["label"]).unwrap_or_else(|| value.clone());
                Some((label, value, text(&option["description"])))
            })
            .collect::<Option<_>>()?;
        (options.len() <= MAX_HARNESS_ITEMS).then_some(())?;
        let key = field["key"].as_str()?.to_owned();
        Some(Self {
            prompt: text(&field["description"])
                .or_else(|| text(&field["title"]))
                .unwrap_or_else(|| key.clone()),
            key,
            several,
            free_text: options.is_empty() || field["custom"] == true,
            options,
        })
    }

    fn value(&self, mut values: Vec<String>) -> Value {
        if self.several {
            Value::from(values)
        } else {
            Value::from(values.pop().unwrap_or_default())
        }
    }

    fn read_text(&self, text: &str) -> Option<Value> {
        let named = |label: &str| {
            self.options
                .iter()
                .find(|(offered, _, _)| offered == label.trim())
                .map(|(_, value, _)| value.clone())
        };
        let offered = if self.several {
            named(text)
                .map(|value| vec![value])
                .or_else(|| text.split(',').map(named).collect())
        } else {
            named(text).map(|value| vec![value])
        };
        offered
            .or_else(|| self.free_text.then(|| vec![text.to_owned()]))
            .map(|values| self.value(values))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn text(text: &str) -> HarnessResponseValue {
        HarnessResponseValue::Answer {
            choice_id: None,
            text: text.to_owned(),
        }
    }

    fn form(fields: &Value) -> Option<Form> {
        Form::read(&json!({"id": "frm_1", "sessionID": "ses_1", "fields": fields}))
    }

    #[test]
    fn fields_are_asked_in_turn_and_answered_together() {
        let options = json!([{"value": "a", "label": "A"}, {"value": "b", "label": "B"}]);
        let mut form = form(&json!([
            {"key": "q0", "type": "string", "description": "Which?", "options": options, "custom": true},
            {"key": "q1", "type": "multiselect", "title": "Many", "options": options, "custom": false},
        ]))
        .unwrap();
        assert_eq!((form.position(), form.prompt()), (0, "Which?".to_owned()));
        assert_eq!(form.choices().len(), 2);
        let choice = HarnessResponseValue::Answer {
            choice_id: Some("option-1".into()),
            text: String::new(),
        };
        assert_eq!(form.answer(&choice), Answered::More);
        assert_eq!(form.position(), 1);
        assert_eq!(form.answer(&text("A, something else")), Answered::Unfit);
        assert_eq!(
            form.answer(&text("A, B")),
            Answered::Complete(json!({"q0": "b", "q1": ["a", "b"]}))
        );
    }

    #[test]
    fn free_text_is_an_answer_where_opencode_takes_it() {
        let mut form = form(&json!([{"key": "q", "type": "string"}])).unwrap();
        assert_eq!(
            form.answer(&text("Neither, both")),
            Answered::Complete(json!({"q": "Neither, both"}))
        );
    }

    #[test]
    fn a_form_that_cannot_be_asked_as_meant_is_refused() {
        for field in [
            json!({"key": "q", "type": "number"}),
            json!({"key": "q", "type": "string", "when": []}),
            json!({"key": "q", "type": "string", "hidden": true}),
        ] {
            assert!(form(&json!([field])).is_none());
        }
        assert!(form(&json!([])).is_none());
    }
}
