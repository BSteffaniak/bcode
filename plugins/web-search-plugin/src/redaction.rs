//! Removes known secrets from text that leaves the plugin.

use bcode_tool::{ToolInvocationResponse, ToolInvocationResult};
use reqwest::Url;

const REPLACEMENT: &str = "[redacted]";

/// Shorter values are no real keys, and replacing them would garble ordinary text.
const MIN_SECRET_BYTES: usize = 6;

/// The secrets of one call, in each form in which they can appear in text.
#[derive(Clone, Default)]
pub struct Redactor {
    /// Longest first, so that a secret containing another one is replaced whole.
    forms: Vec<String>,
}

impl Redactor {
    pub fn new(secrets: impl IntoIterator<Item = String>) -> Self {
        let mut forms = secrets
            .into_iter()
            .filter(|secret| secret.trim().len() >= MIN_SECRET_BYTES)
            .flat_map(|secret| written_forms(secret.trim()))
            .collect::<Vec<_>>();
        forms.sort_by(|left, right| right.len().cmp(&left.len()).then_with(|| left.cmp(right)));
        forms.dedup();
        Self { forms }
    }

    pub fn text(&self, text: &str) -> String {
        self.forms.iter().fold(text.to_owned(), |text, form| {
            if text.contains(form.as_str()) {
                text.replace(form.as_str(), REPLACEMENT)
            } else {
                text
            }
        })
    }

    pub fn value(&self, value: &mut serde_json::Value) {
        match value {
            serde_json::Value::String(text) => *text = self.text(text),
            serde_json::Value::Array(values) => {
                for value in values {
                    self.value(value);
                }
            }
            serde_json::Value::Object(map) => {
                for value in map.values_mut() {
                    self.value(value);
                }
            }
            _ => {}
        }
    }

    /// `response`, whose parts the web tools fill, without the secrets.
    pub fn response(&self, mut response: ToolInvocationResponse) -> ToolInvocationResponse {
        response.output = self.text(&response.output);
        if let Some(ToolInvocationResult::Artifact { artifact }) = &mut response.result {
            self.value(&mut artifact.metadata);
        }
        response
    }
}

/// `secret` as it is, in a JSON string, in `Debug` text, and in a URL, where the writing of a
/// space and the case of the escapes vary.
fn written_forms(secret: &str) -> Vec<String> {
    let json = serde_json::Value::from(secret).to_string();
    let debug = format!("{secret:?}");
    let mut forms = vec![
        secret.to_owned(),
        json[1..json.len() - 1].to_owned(),
        debug[1..debug.len() - 1].to_owned(),
    ];
    if let Ok(url) = Url::parse_with_params("http://host", [("k", secret)]) {
        let query = url.query().unwrap_or_default();
        let form = query.strip_prefix("k=").unwrap_or(query);
        let percent = form.replace('+', "%20");
        for form in [form, &percent] {
            forms.push(form.to_owned());
            forms.push(lowercase_escapes(form));
        }
    }
    forms
}

fn lowercase_escapes(encoded: &str) -> String {
    let mut escape = 0;
    encoded
        .chars()
        .map(|character| {
            if character == '%' {
                escape = 2;
            } else if escape > 0 {
                escape -= 1;
                return character.to_ascii_lowercase();
            }
            character
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_is_replaced_in_each_written_form() {
        let redactor = Redactor::new(["ab+c/d \"e".to_owned()]);
        for text in [
            "ab+c/d \"e",
            "ab+c/d \\\"e",
            "ab%2Bc%2Fd+%22e",
            "ab%2Bc%2Fd%20%22e",
            "ab%2bc%2fd%20%22e",
        ] {
            assert_eq!(redactor.text(&format!("<{text}>")), "<[redacted]>");
        }
    }

    #[test]
    fn a_secret_containing_another_is_replaced_whole() {
        let redactor = Redactor::new(["secret".to_owned(), "secret-longer".to_owned()]);
        assert_eq!(
            redactor.text("secret-longer secret"),
            "[redacted] [redacted]"
        );
    }

    #[test]
    fn blank_and_tiny_values_do_not_garble_text() {
        let redactor = Redactor::new([String::new(), "  ".to_owned(), "a".to_owned()]);
        assert_eq!(redactor.text("a banana"), "a banana");
    }
}
