//! Reading the front matter of a skill file.

use bcode_skill_models::SkillError;
use serde::de::DeserializeOwned;

/// Read YAML or TOML front matter.
///
/// Skills often have one-line texts that YAML takes for something else, such as
/// `description: Use when: tests fail`. When the front matter is not valid, those are read as they
/// are written.
pub fn parse<T: DeserializeOwned + Default>(front_matter: &str) -> Result<T, SkillError> {
    // The delimiter is on the first line of the file, so errors name the line in the file.
    let front_matter = format!("\n{front_matter}");
    // YAML is no valid TOML, unless there is no key at all.
    if front_matter.parse::<toml::Table>().is_ok() {
        return toml::from_str(&front_matter).map_err(|error| {
            SkillError::InvalidMetadata(format!("invalid front matter: {error}"))
        });
    }
    yaml_serde::from_str::<Option<T>>(&front_matter)
        // The first error may be about a text that is fine once it is quoted.
        .or_else(|_| yaml_serde::from_str::<Option<T>>(&quote_texts(&front_matter)))
        .map(Option::unwrap_or_default)
        .map_err(|error| SkillError::InvalidMetadata(format!("invalid front matter: {error}")))
}

/// Put quotes around the unquoted texts that YAML would not read as text. Every other line keeps
/// its number.
fn quote_texts(front_matter: &str) -> String {
    let lines = front_matter.lines().collect::<Vec<_>>();
    let mut output = String::new();
    let mut next = 0;
    while let Some(line) = lines.get(next) {
        let start = value_start(line);
        let (key, first) = line.split_at(start.value);
        // Only the lines of a value are deeper than its key, unless its first line is empty.
        let end = if first.trim().is_empty() {
            next + 1
        } else {
            lines[next + 1..]
                .iter()
                .position(|line| !line.trim().is_empty() && indent(line) <= start.key)
                .map_or(lines.len(), |count| next + 1 + count)
        };
        let further = &lines[next + 1..end];
        if first.trim().is_empty() || first.starts_with(['|', '>', '#']) || is_value(first, further)
        {
            for line in &lines[next..end] {
                output.push_str(line);
                output.push('\n');
            }
        } else {
            output.push_str(key);
            output.push_str(&quote(first, further));
            output.push('\n');
            output.extend(further.iter().map(|_| '\n'));
        }
        next = end;
    }
    output
}

struct ValueStart {
    /// The column of the key, or of the list item.
    key: usize,
    /// The byte offset of the value.
    value: usize,
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

/// Where the value of a `key: value` or `- value` line starts.
fn value_start(line: &str) -> ValueStart {
    let mut key = indent(line);
    let mut value = key;
    while let Some(item) = line[value..].strip_prefix("- ") {
        key = value;
        value = line.len() - item.trim_start_matches(' ').len();
    }
    if let Some((name, rest)) = line[value..].split_once(':')
        && !name.is_empty()
        && name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
        && (rest.is_empty() || rest.starts_with(' '))
    {
        key = value;
        value = line.len() - rest.trim_start_matches(' ').len();
    }
    ValueStart { key, value }
}

/// Whether the lines are one value of the kind that they look like. A list or mapping that is not
/// closed is one too, but damaged.
fn is_value(first: &str, further: &[&str]) -> bool {
    let mut value = first.to_owned();
    for line in further {
        value.push('\n');
        value.push_str(line);
    }
    let closed = |open, close| value.matches(open).count() <= value.matches(close).count();
    if first.starts_with('[') && !closed('[', ']') || first.starts_with('{') && !closed('{', '}') {
        return true;
    }
    match yaml_serde::from_str(&value) {
        Ok(yaml_serde::Value::Mapping(_)) => first.starts_with('{'),
        Ok(yaml_serde::Value::Sequence(_)) => first.starts_with('['),
        Ok(_) => true,
        Err(_) => false,
    }
}

/// The lines as one quoted text, with line breaks folded as YAML does.
fn quote(first: &str, further: &[&str]) -> String {
    let mut text = first.trim().to_owned();
    for line in further.iter().map(|line| line.trim()) {
        if line.is_empty() {
            text.push('\n');
        } else {
            if !text.ends_with('\n') {
                text.push(' ');
            }
            text.push_str(line);
        }
    }
    // Quotes around the whole text are not part of it, also when it has escapes YAML lacks.
    if let Some(quoted) = text
        .strip_prefix('"')
        .and_then(|text| text.strip_suffix('"'))
        && !quoted.replace("\\\"", "").contains('"')
    {
        text = quoted.replace("\\\"", "\"");
    }
    let escaped = text
        .trim_end()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\t', "\\t");
    format!("\"{escaped}\"")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn description(value: &str) -> String {
        let front_matter = format!("name: a\ndescription: {value}\nversion: 1.10");
        let fields = parse::<BTreeMap<String, String>>(&front_matter)
            .unwrap_or_else(|error| panic!("{value}: {error}"));
        assert_eq!(fields["version"], "1.10");
        fields["description"].clone()
    }

    #[test]
    fn one_line_texts_are_read_as_written() {
        for text in [
            r"Search C:\tools and C:\new for \d+",
            r#"Say "hello" to 'them'"#,
            r#""Quoted" at the start"#,
            "Use when: the build fails: badly",
            "Ends with a colon:",
            "[beta] Try it",
            "[file] [mode]",
            "{a} or {b}",
            "@mention `code` 100% *all*",
            "*all* of it",
            "`code` first",
            "%d of them",
            "- not a list",
            "C# and é",
            "true",
            "12",
        ] {
            assert_eq!(description(text), text);
        }
    }

    #[test]
    fn quoted_and_multi_line_texts_are_read_as_yaml() {
        for (value, text) in [
            (r"'C:\tools: it''s'", r"C:\tools: it's"),
            (r#""a \"b\"\nc: \\d""#, "a \"b\"\nc: \\d"),
            (r#""Match \d+ and \"x\"""#, r#"Match \d+ and "x""#),
            ("first\n  second", "first second"),
            (
                "first\n  note: second\n\n  third",
                "first note: second\nthird",
            ),
            ("|\n  a: b\n    \\d\n\n  - c", "a: b\n  \\d\n\n- c\n"),
            (">-\n  first\n  note: second", "first note: second"),
        ] {
            assert_eq!(description(value), text, "{value}");
        }
    }

    #[test]
    fn a_text_that_needs_quotes_leaves_the_other_values_alone() {
        #[derive(Debug, Default, PartialEq, serde::Deserialize)]
        struct Fields {
            description: String,
            block: String,
            quoted: String,
            lists: BTreeMap<String, Vec<String>>,
        }
        let fields = parse::<Fields>(
            "# comment\ndescription: Use when: needed\nblock: |\n  key: a: b\n\n  [open\nquoted: \"one\n  two\"\nlists:\n  flow: [a,\n    'b: c']\n  block:\n  - d: e: f\n  - \"g\"\n",
        )
        .unwrap_err()
        .to_string();
        // A list item with a key is no text. It is on this line of the file.
        assert!(fields.contains("line 14"), "{fields}");

        let fields = parse::<Fields>(
            "# comment\ndescription: Use when: needed\nblock: |\n  key: a: b\n\n  [open\nquoted: \"one\n  two\"\nlists:\n  flow: [a,\n    'b: c']\n  block:\n  - Run(d: e)\n  - \"g\"\n",
        )
        .unwrap();
        assert_eq!(
            fields,
            Fields {
                description: "Use when: needed".to_owned(),
                block: "key: a: b\n\n[open\n".to_owned(),
                quoted: "one two".to_owned(),
                lists: BTreeMap::from([
                    ("flow".to_owned(), vec!["a".to_owned(), "b: c".to_owned()]),
                    (
                        "block".to_owned(),
                        vec!["Run(d: e)".to_owned(), "g".to_owned()]
                    ),
                ]),
            }
        );
    }

    #[test]
    fn toml_is_read_and_invalid_front_matter_names_its_line() {
        #[derive(Debug, Default, serde::Deserialize)]
        struct Keywords {
            #[serde(rename = "keywords")]
            _keywords: Vec<String>,
        }
        let fields =
            parse::<BTreeMap<String, String>>("name = \"a: b\"\ndescription = 'C:\\d'").unwrap();
        assert_eq!(fields["name"], "a: b");
        assert_eq!(fields["description"], r"C:\d");

        assert!(
            parse::<BTreeMap<String, String>>("# nothing")
                .unwrap()
                .is_empty()
        );
        let error = parse::<BTreeMap<String, String>>("name: a\nkeywords: [b")
            .unwrap_err()
            .to_string();
        assert!(error.contains("line 3"), "{error}");

        // The type of a value is wrong, or a text before the mistake needs quotes.
        for front_matter in [
            "name = \"a\"\n\nkeywords = 'b'",
            "name: a\ndescription: b\nkeywords: b",
            "name: a: b\n\nkeywords: b",
            "name: a: b\n  c\nkeywords: [b",
        ] {
            let error = parse::<Keywords>(front_matter).unwrap_err().to_string();
            assert!(error.contains("line 4"), "{front_matter}: {error}");
        }
    }
}
