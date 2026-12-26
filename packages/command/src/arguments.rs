//! How text a user typed after a command becomes the arguments the command declares.
//!
//! The rule is the same for every plugin; `docs/plugins.md` describes it for users and plugin
//! authors. A command that declares no arguments, or one named [`RAW_ARGUMENTS`], takes the
//! typed text whole and splits it itself. Any other command gets one value per declared name:
//!
//! * Whitespace separates values. A value that starts with `"` or `'` runs to the matching
//!   quote and may contain whitespace. Within double quotes `\"` and `\\` stand for `"` and
//!   `\`; every other backslash is literal, as is a quote inside an unquoted value.
//! * `name=value` gives the declared argument `name`. Text before the `=` that is not a plain
//!   name, as in a URL, makes the whole a value; so do quotes around the whole.
//! * The other values fill the arguments not given by name, in declaration order.

use crate::{CommandArgumentContribution, CommandContribution};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt::Write as _;

/// The argument that carries typed text a frontend has not split.
pub const RAW_ARGUMENTS: &str = "arguments";

/// Why arguments do not match what a command declares.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ArgumentProblem {
    /// A required argument was not given.
    #[error("missing argument `{0}`")]
    Missing(String),
    /// A named argument is not declared.
    #[error("unknown argument `{0}`")]
    Unknown(String),
    /// An argument was given by name more than once.
    #[error("argument `{0}` is given more than once")]
    Repeated(String),
    /// More values were given than the command declares.
    #[error("unexpected value `{0}`; put quotes around a value with spaces")]
    Surplus(String),
    /// A quoted value has no closing quote, or text directly after it.
    #[error("a quoted value must end with its closing quote")]
    Quote,
}

/// Arguments that do not match a command, with the command's usage.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{problem}; usage: {usage}")]
pub struct ArgumentError {
    /// What does not match.
    pub problem: ArgumentProblem,
    /// How to give the arguments; see [`CommandContribution::usage`].
    pub usage: String,
}

impl CommandContribution {
    /// Whether the command takes the typed text whole, as [`RAW_ARGUMENTS`].
    #[must_use]
    pub fn takes_raw_arguments(&self) -> bool {
        self.arguments.is_empty()
            || self
                .arguments
                .iter()
                .any(|argument| argument.name == RAW_ARGUMENTS)
    }

    /// How the command is given its arguments: `/name <required> [optional]`.
    ///
    /// A command without a slash name is named by its id.
    #[must_use]
    pub fn usage(&self) -> String {
        let mut usage = self
            .slash_name()
            .map_or_else(|| self.id.clone(), |name| format!("/{name}"));
        for CommandArgumentContribution { name, required, .. } in &self.arguments {
            let _ = if *required {
                write!(usage, " <{name}>")
            } else {
                write!(usage, " [{name}]")
            };
        }
        usage
    }

    /// The arguments of `line`, a typed slash command, for an invocation of this command.
    ///
    /// They are the text after the command's name as [`RAW_ARGUMENTS`], or none when there is
    /// no such text; [`Self::resolve_arguments`] matches them. A command that takes the text
    /// whole gets its whitespace collapsed to single spaces.
    #[must_use]
    pub fn typed_arguments(&self, line: &str) -> Option<String> {
        let text = line.trim().split_once(char::is_whitespace)?.1.trim_start();
        Some(if self.takes_raw_arguments() {
            text.split_whitespace().collect::<Vec<_>>().join(" ")
        } else {
            text.to_owned()
        })
    }

    /// The arguments to invoke the command with, given `args`.
    ///
    /// `args` holds either [`RAW_ARGUMENTS`] alone, which is matched to the declared
    /// arguments, or arguments by name. Those of a command that takes the text whole are
    /// returned as they are, unless a required one is missing.
    ///
    /// # Errors
    ///
    /// * [`ArgumentProblem::Missing`] when a required argument is not given.
    /// * [`ArgumentProblem::Unknown`], `Repeated`, `Surplus` or `Quote` when the given ones do
    ///   not match the declaration.
    pub fn resolve_arguments(
        &self,
        mut args: BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, String>, ArgumentError> {
        let resolved = if self.takes_raw_arguments() {
            Ok(args)
        } else if args.len() == 1
            && let Some(text) = args.remove(RAW_ARGUMENTS)
        {
            self.match_text(&text)
        } else {
            args.keys()
                .find(|name| !self.declares(name))
                .map_or(Ok(()), |name| Err(ArgumentProblem::Unknown(name.clone())))
                .map(|()| args)
        };
        resolved
            .and_then(|args| {
                self.arguments
                    .iter()
                    .find(|argument| argument.required && !args.contains_key(&argument.name))
                    .map_or(Ok(args), |argument| {
                        Err(ArgumentProblem::Missing(argument.name.clone()))
                    })
            })
            .map_err(|problem| ArgumentError {
                problem,
                usage: self.usage(),
            })
    }

    fn declares(&self, name: &str) -> bool {
        self.arguments.iter().any(|argument| argument.name == name)
    }

    fn match_text(&self, text: &str) -> Result<BTreeMap<String, String>, ArgumentProblem> {
        let mut args = BTreeMap::new();
        let mut values = Vec::new();
        for Given { name, value } in split(text)? {
            match name {
                None => values.push(value),
                Some(name) if !self.declares(&name) => {
                    return Err(ArgumentProblem::Unknown(name));
                }
                Some(name) => {
                    if args.insert(name.clone(), value).is_some() {
                        return Err(ArgumentProblem::Repeated(name));
                    }
                }
            }
        }
        let mut open = self
            .arguments
            .iter()
            .filter(|argument| !args.contains_key(&argument.name))
            .map(|argument| argument.name.clone())
            .collect::<Vec<_>>()
            .into_iter();
        for value in values {
            let Some(name) = open.next() else {
                return Err(ArgumentProblem::Surplus(value));
            };
            args.insert(name, value);
        }
        Ok(args)
    }
}

/// `value` as a user types it to give exactly that value by position: in quotes where it would
/// otherwise be split, or be taken for a quote or a `name=value`.
#[must_use]
pub fn typed_value(value: &str) -> Cow<'_, str> {
    let plain = !value.is_empty()
        && !value.starts_with(['"', '\''])
        && !value.contains(char::is_whitespace)
        && leading_name(value).is_none();
    if plain {
        Cow::Borrowed(value)
    } else {
        Cow::Owned(format!(
            "\"{}\"",
            value.replace('\\', r"\\").replace('"', "\\\"")
        ))
    }
}

/// One value of the typed text.
struct Given {
    /// The name it was given by, declared or not.
    name: Option<String>,
    value: String,
}

fn split(text: &str) -> Result<Vec<Given>, ArgumentProblem> {
    let mut given = Vec::new();
    let mut rest = text.trim_start();
    while !rest.is_empty() {
        let name = leading_name(rest);
        if let Some(name) = name {
            rest = &rest[name.len() + 1..];
        }
        let (value, after) = leading_value(rest)?;
        given.push(Given {
            name: name.map(str::to_owned),
            value,
        });
        rest = after.trim_start();
    }
    Ok(given)
}

/// The name of a `name=value` at the start of `text`.
fn leading_name(text: &str) -> Option<&str> {
    let (name, _) = text.split_once('=')?;
    (name.starts_with(|first: char| first.is_ascii_alphabetic())
        && name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "_-.".contains(character)))
    .then_some(name)
}

/// The value at the start of `text`, and the text after it.
fn leading_value(text: &str) -> Result<(String, &str), ArgumentProblem> {
    let Some(quote) = text.chars().next().filter(|first| "\"'".contains(*first)) else {
        let (value, rest) = text.split_at(text.find(char::is_whitespace).unwrap_or(text.len()));
        return Ok((value.to_owned(), rest));
    };
    let mut value = String::new();
    let mut characters = text[1..].chars();
    while let Some(character) = characters.next() {
        if character == quote {
            let rest = characters.as_str();
            return if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                Ok((value, rest))
            } else {
                Err(ArgumentProblem::Quote)
            };
        }
        let escaped = (quote == '"' && character == '\\')
            .then(|| characters.clone().next())
            .flatten()
            .filter(|next| "\"\\".contains(*next));
        if let Some(escaped) = escaped {
            characters.next();
            value.push(escaped);
        } else {
            value.push(character);
        }
    }
    Err(ArgumentProblem::Quote)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CommandArgumentKind, CommandSurface, SlashCommandContribution};
    use std::collections::BTreeSet;

    /// `/make` with `arguments`, each a name and whether it is required.
    fn command(arguments: &[(&str, bool)]) -> CommandContribution {
        CommandContribution {
            surfaces: BTreeSet::from([CommandSurface::Slash]),
            slash: Some(SlashCommandContribution {
                name: "make".to_owned(),
                aliases: BTreeSet::new(),
            }),
            arguments: arguments
                .iter()
                .map(|(name, required)| CommandArgumentContribution {
                    name: (*name).to_owned(),
                    kind: CommandArgumentKind::String,
                    required: *required,
                    description: None,
                })
                .collect(),
            ..CommandContribution::host_palette("test.make", "Make", "Make", "test")
        }
    }

    fn named(args: &[(&str, &str)]) -> BTreeMap<String, String> {
        args.iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn typed(
        command: &CommandContribution,
        line: &str,
    ) -> Result<BTreeMap<String, String>, String> {
        let args = command
            .typed_arguments(line)
            .map(|text| (RAW_ARGUMENTS.to_owned(), text))
            .into_iter()
            .collect();
        command
            .resolve_arguments(args)
            .map_err(|error| error.to_string())
    }

    #[test]
    fn values_match_by_position_and_by_name() {
        let make = command(&[("id", true), ("source", true), ("focus", false)]);
        for (line, expected) in [
            ("/make a b", named(&[("id", "a"), ("source", "b")])),
            (
                "/make  a\tb \n c ",
                named(&[("id", "a"), ("source", "b"), ("focus", "c")]),
            ),
            (
                "/make source=b a c",
                named(&[("id", "a"), ("source", "b"), ("focus", "c")]),
            ),
            (
                "/make a https://example.com/watch?v=1&t=2",
                named(&[("id", "a"), ("source", "https://example.com/watch?v=1&t=2")]),
            ),
            (
                "/make a source=https://example.com/watch?v=1",
                named(&[("id", "a"), ("source", "https://example.com/watch?v=1")]),
            ),
        ] {
            assert_eq!(typed(&make, line), Ok(expected), "{line}");
        }
    }

    #[test]
    fn quotes_keep_a_value_whole() {
        let make = command(&[("id", true), ("focus", false)]);
        for (line, focus) in [
            (r#"/make a "two  words""#, "two  words"),
            ("/make a 'two words'", "two words"),
            (r#"/make a focus="two words""#, "two words"),
            ("/make a \"two\nlines\"", "two\nlines"),
            (r#"/make a "say \"hi\" \\ C:\new""#, r#"say "hi" \ C:\new"#),
            (r"/make a 'back\slash\'", r"back\slash\"),
            (r"/make a C:\new\", r"C:\new\"),
            ("/make a don't", "don't"),
            (r#"/make a "id=b""#, "id=b"),
            (r#"/make a """#, ""),
            ("/make a focus=", ""),
            ("/make a 'häß \u{1f600}'", "häß \u{1f600}"),
        ] {
            assert_eq!(
                typed(&make, line),
                Ok(named(&[("id", "a"), ("focus", focus)])),
                "{line}"
            );
        }
    }

    #[test]
    fn a_typed_value_gives_the_value_back() {
        let make = command(&[("id", true)]);
        for (value, text) in [
            ("review", "review"),
            ("don't", "don't"),
            (r"C:\new\", r"C:\new\"),
            ("https://example.com/?v=1", "https://example.com/?v=1"),
            ("env=prod", r#""env=prod""#),
            ("two words", r#""two words""#),
            ("", r#""""#),
            (r#"'a" \ b\"#, r#""'a\" \\ b\\""#),
        ] {
            assert_eq!(typed_value(value), text);
            assert_eq!(
                typed(&make, &format!("/make {text}")),
                Ok(named(&[("id", value)])),
                "{text}"
            );
        }
    }

    #[test]
    fn mismatches_name_the_problem_and_the_usage() {
        let make = command(&[("id", true), ("focus", false)]);
        for (line, problem) in [
            ("/make", "missing argument `id`"),
            ("/make   ", "missing argument `id`"),
            ("/make focus=b", "missing argument `id`"),
            ("/make a size=2", "unknown argument `size`"),
            ("/make id=a id=b", "argument `id` is given more than once"),
            (
                "/make a two words",
                "unexpected value `words`; put quotes around a value with spaces",
            ),
            (
                "/make a 'open",
                "a quoted value must end with its closing quote",
            ),
            (
                r#"/make a "b"c"#,
                "a quoted value must end with its closing quote",
            ),
        ] {
            assert_eq!(
                typed(&make, line),
                Err(format!("{problem}; usage: /make <id> [focus]")),
                "{line}"
            );
        }
    }

    #[test]
    fn arguments_given_by_name_follow_the_same_declaration() {
        let make = command(&[("id", true), ("focus", false)]);
        let given = named(&[("id", "a b"), ("focus", "'c")]);
        assert_eq!(make.resolve_arguments(given.clone()), Ok(given));
        for (args, problem) in [
            (named(&[]), ArgumentProblem::Missing("id".to_owned())),
            (
                named(&[("id", "a"), ("size", "2")]),
                ArgumentProblem::Unknown("size".to_owned()),
            ),
            (
                named(&[("id", "a"), (RAW_ARGUMENTS, "b")]),
                ArgumentProblem::Unknown(RAW_ARGUMENTS.to_owned()),
            ),
        ] {
            assert_eq!(make.resolve_arguments(args).unwrap_err().problem, problem);
        }
    }

    #[test]
    fn a_command_that_splits_its_text_itself_gets_it_whole() {
        for raw in [command(&[]), command(&[(RAW_ARGUMENTS, false)])] {
            assert_eq!(
                typed(&raw, "/make  it's  \"a b\" --until c=d"),
                Ok(named(&[(RAW_ARGUMENTS, "it's \"a b\" --until c=d")]))
            );
            assert_eq!(typed(&raw, "/make"), Ok(named(&[])));
            let other = named(&[("label.kind", "x")]);
            assert_eq!(raw.resolve_arguments(other.clone()), Ok(other));
        }
    }

    #[test]
    fn a_command_that_splits_its_text_itself_can_require_it() {
        let raw = command(&[(RAW_ARGUMENTS, true)]);
        assert_eq!(
            typed(&raw, "/make a  b"),
            Ok(named(&[(RAW_ARGUMENTS, "a b")]))
        );
        assert_eq!(
            typed(&raw, "/make"),
            Err("missing argument `arguments`; usage: /make <arguments>".to_owned())
        );
    }

    #[test]
    fn usage_without_a_slash_name_names_the_command() {
        let mut make = command(&[("id", true)]);
        make.surfaces = BTreeSet::from([CommandSurface::Palette]);
        assert_eq!(make.usage(), "test.make <id>");
    }
}
