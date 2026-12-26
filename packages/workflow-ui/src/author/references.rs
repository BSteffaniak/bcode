//! Finding and renaming the step outputs a CEL expression reads.
//!
//! The editor keeps `steps.<key>` and `steps['<key>']` pointing at the steps they name. It reads
//! the source as tokens rather than parsing it, so an expression that is not finished yet can
//! still be edited: strings and comments are passed over, and `steps` counts only as a variable,
//! not as a field of something else. A step read by a computed key (`steps[name]`) names no step
//! and is not reported.

use std::ops::Range;

/// CEL words that cannot be selected as a field.
const RESERVED: [&str; 21] = [
    "as",
    "break",
    "const",
    "continue",
    "else",
    "false",
    "for",
    "function",
    "if",
    "import",
    "in",
    "let",
    "loop",
    "namespace",
    "null",
    "package",
    "return",
    "true",
    "var",
    "void",
    "while",
];

/// One read of a step's output.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Reference {
    key: String,
    /// The accessor after `steps`: `.key` or `['key']`.
    accessor: Range<usize>,
    /// Whether the accessor is optional: `.?key` or `[?'key']`.
    optional: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token<'a> {
    Word(&'a str),
    /// A string literal's value; `None` when it is not plain text.
    Text(Option<String>),
    Mark(char),
}

const fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// The value of a string literal's body, when it has only escapes of itself.
fn unescape(body: &str) -> Option<String> {
    let mut value = String::new();
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            value.push(chars.next().filter(|c| "\\'\"`?".contains(*c))?);
        } else {
            value.push(c);
        }
    }
    Some(value)
}

/// The length of the string literal at the start of `text`, from its opening quote, and its
/// body. An unclosed one reaches to the end.
fn string_literal(text: &str, raw: bool) -> (usize, &str) {
    let quote = &text[..1];
    let triple = quote.repeat(3);
    let fence = if text.starts_with(&triple) {
        triple.as_str()
    } else {
        quote
    };
    let mut at = fence.len();
    while at < text.len() {
        if text[at..].starts_with(fence) {
            return (at + fence.len(), &text[fence.len()..at]);
        }
        let mut step = text[at..].chars();
        let c = step.next();
        if c == Some('\\') && !raw {
            step.next();
        }
        at = text.len() - step.as_str().len();
    }
    (text.len(), &text[fence.len()..])
}

/// The tokens of `source` with where they are, without spaces and comments.
fn tokens(source: &str) -> Vec<(Range<usize>, Token<'_>)> {
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(c) = source[at..].chars().next() {
        let rest = &source[at..];
        let (length, token) = if c.is_whitespace() {
            at += c.len_utf8();
            continue;
        } else if rest.starts_with("//") {
            at += rest.find('\n').unwrap_or(rest.len());
            continue;
        } else if c == '"' || c == '\'' {
            let (length, body) = string_literal(rest, false);
            (length, Token::Text(unescape(body)))
        } else if is_word(c) {
            let length = rest.find(|c| !is_word(c)).unwrap_or(rest.len());
            let word = &rest[..length];
            let prefix = word.to_ascii_lowercase();
            if matches!(prefix.as_str(), "r" | "b" | "rb" | "br")
                && rest[length..].starts_with(['"', '\''])
            {
                let raw = prefix.contains('r');
                let (literal, body) = string_literal(&rest[length..], raw);
                let text = (prefix == "r").then(|| body.to_owned());
                (length + literal, Token::Text(text))
            } else {
                (length, Token::Word(word))
            }
        } else {
            (c.len_utf8(), Token::Mark(c))
        };
        found.push((at..at + length, token));
        at += length;
    }
    found
}

fn references(source: &str) -> Vec<Reference> {
    let tokens = tokens(source);
    let mut found = Vec::new();
    for index in 0..tokens.len() {
        let is_field = index > 0
            && matches!(tokens[index - 1].1, Token::Mark('.' | '?'))
            && follows_selection(&tokens, index);
        if tokens[index].1 != Token::Word("steps") || is_field {
            continue;
        }
        let mut rest = tokens[index + 1..].iter();
        let Some((open, Token::Mark(mark @ ('.' | '[')))) = rest.next() else {
            continue;
        };
        let mut next = rest.next();
        let optional = matches!(next, Some((_, Token::Mark('?'))));
        if optional {
            next = rest.next();
        }
        let (key, end) = match (mark, next) {
            ('.', Some((range, Token::Word(key)))) => ((*key).to_owned(), range.end),
            ('[', Some((_, Token::Text(Some(key))))) => match rest.next() {
                Some((range, Token::Mark(']'))) => (key.clone(), range.end),
                _ => continue,
            },
            _ => continue,
        };
        found.push(Reference {
            key,
            accessor: open.start..end,
            optional,
        });
    }
    found
}

/// Whether the token at `index` is selected from what precedes it: it follows `.` or `.?`, as
/// opposed to the `?` of a condition.
fn follows_selection(tokens: &[(Range<usize>, Token<'_>)], index: usize) -> bool {
    match tokens[index - 1].1 {
        Token::Mark('.') => true,
        Token::Mark('?') => index > 1 && tokens[index - 2].1 == Token::Mark('.'),
        _ => false,
    }
}

/// Whether `source` reads the output of step `key`.
#[must_use]
pub fn reads(source: &str, key: &str) -> bool {
    references(source)
        .iter()
        .any(|reference| reference.key == key)
}

/// `source` with every read of step `old` reading step `new` instead; `None` when it reads `old`
/// nowhere.
#[must_use]
pub fn renamed(source: &str, old: &str, new: &str) -> Option<String> {
    let mut result = String::new();
    let mut copied = 0;
    for reference in references(source) {
        if reference.key != old {
            continue;
        }
        result.push_str(&source[copied..reference.accessor.start]);
        result.push_str(&accessor(new, reference.optional));
        copied = reference.accessor.end;
    }
    (copied > 0).then(|| {
        result.push_str(&source[copied..]);
        result
    })
}

/// How an expression selects step `key` from `steps`.
fn accessor(key: &str, optional: bool) -> String {
    let mark = if optional { "?" } else { "" };
    let is_field = key.chars().all(is_word)
        && !key.starts_with(|c: char| c.is_ascii_digit())
        && !RESERVED.contains(&key);
    if is_field {
        format!(".{mark}{key}")
    } else {
        let quoted = key.replace('\\', "\\\\").replace('\'', "\\'");
        format!("[{mark}'{quoted}']")
    }
}

#[cfg(test)]
mod tests {
    use bcode_workflow::expr::{CelEvaluator, ExpressionEvaluator};

    use super::*;

    #[test]
    fn a_renamed_reference_is_the_one_the_engine_reads() {
        let engine = CelEvaluator::default();
        for (source, new, expected) in [
            ("steps.build.output.ok", "make", "steps.make.output.ok"),
            ("steps['build'].output", "make", "steps.make.output"),
            ("steps[\"build\"].output", "a-b", "steps['a-b'].output"),
            ("steps . build.output + 1", "in", "steps ['in'].output + 1"),
            (
                "has(steps.build.output) ? steps.build.output : steps.other.output",
                "1st",
                "has(steps['1st'].output) ? steps['1st'].output : steps.other.output",
            ),
            (
                "true ? steps.build : null",
                "it's",
                "true ? steps['it\\'s'] : null",
            ),
            (
                "{'steps.build': steps.build}",
                "b",
                "{'steps.build': steps.b}",
            ),
        ] {
            assert_eq!(renamed(source, "build", new).as_deref(), Some(expected));
            let read = engine
                .analyze(expected)
                .expect("the renamed expression parses")
                .expect("analyzed");
            assert!(read.steps.contains(new), "{expected}: {read:?}");
            assert!(!read.steps.contains("build"), "{expected}: {read:?}");
        }
    }

    #[test]
    fn only_reads_of_the_step_count() {
        for source in [
            "input.steps.build",
            "'steps.build'",
            "\"it's\" + 'steps.build'",
            "r'\\' + 'steps.build'",
            "'''a ' steps.build'''",
            "steps.builder.output",
            "mysteps.build",
            "steps[name]",
            "1 // steps.build",
            "steps",
            "'unclosed steps.build",
        ] {
            assert!(!reads(source, "build"), "{source}");
            assert_eq!(renamed(source, "build", "x"), None, "{source}");
        }
        assert!(reads("steps.?build.output", "build"));
        assert_eq!(
            renamed("steps[?'build']", "build", "b").as_deref(),
            Some("steps.?b")
        );
    }
}
