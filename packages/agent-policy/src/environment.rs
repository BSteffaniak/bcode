//! Environment prefixes are operation facts, not an implicit permission action.

use crate::shell_subject::{Subject, literal as static_value, validate_executable};
use bcode_shell_command_analysis_models::{ShellArgumentShape, ShellCommand, ShellWord};
use std::borrow::Cow;

/// Normalize reviewed env prefixes without cloning or draining argument vectors.
pub fn effective_command(command: &ShellCommand) -> Result<Subject<'_>, &'static str> {
    let mut subject = Subject::original(command);
    let mut changed = !command.assignments.is_empty();
    while matches!(
        static_value(&subject.executable),
        Some("env" | "/usr/bin/env" | "/bin/env")
    ) {
        let utility = utility(subject.arguments)?;
        let index = utility.executable_index;
        let Some(executable) = subject.arguments.get(index) else {
            break;
        };
        subject.has_assignments |= utility.has_assignments;
        subject.inert_assignments &= utility.inert_assignments;
        subject.executable = Cow::Borrowed(executable);
        subject.arguments = &subject.arguments[index + 1..];
        changed = true;
    }
    validate_executable(&subject.executable)?;
    if changed {
        if let Some(offset) = subject
            .executable
            .span()
            .start
            .checked_sub(command.span.start)
            && let Some(source) = command.source.get(offset as usize..)
        {
            subject.add_candidate(Cow::Borrowed(source));
        }
        subject.add_canonical();
    }
    Ok(subject)
}

pub struct Utility {
    pub executable_index: usize,
    pub has_assignments: bool,
    pub inert_assignments: bool,
}

/// Variables that keep a command what it is, each with the exact values reviewed for it.
///
/// An entry needs a review of what programs do with that variable and value: it must not make any
/// of them run, load or read something else, nor weaken what they check. Names and values match
/// exactly, and everything that is not listed counts as able to change the command.
const INERT: [(&str, &[&str]); 12] = [
    // Editors that accept what is there. Git itself knows `:` as the editor that does nothing.
    ("EDITOR", &["true"]),
    ("VISUAL", &["true"]),
    ("GIT_EDITOR", &["true", ":"]),
    ("GIT_SEQUENCE_EDITOR", &["true", ":"]),
    // Pagers that only print.
    ("PAGER", &["cat"]),
    ("GIT_PAGER", &["cat"]),
    ("GH_PAGER", &["cat"]),
    // Programs that do not wait for a person, take no optional locks and print plain text.
    ("CI", &["1", "true"]),
    ("GIT_TERMINAL_PROMPT", &["0"]),
    ("GH_PROMPT_DISABLED", &["1"]),
    ("GIT_OPTIONAL_LOCKS", &["0"]),
    ("NO_COLOR", &["1"]),
];

/// Whether setting `name` to `value` before a command is reviewed to leave the command what it is;
/// see [`INERT`].
pub fn is_inert(name: &str, value: &str) -> bool {
    INERT
        .iter()
        .any(|(inert, values)| *inert == name && values.contains(&value))
}

/// Parse the reviewed env launcher grammar shared by effective commands and restriction views.
pub fn utility(arguments: &[ShellWord]) -> Result<Utility, &'static str> {
    let mut index = 0;
    let mut options = true;
    let mut has_assignments = false;
    let mut inert_assignments = true;
    while let Some(word) = arguments.get(index) {
        if is_unknown_assignment(word) {
            has_assignments = true;
            inert_assignments = false;
            options = false;
            index += 1;
            continue;
        }
        let value = static_value(word).ok_or(
            "env command prefix or executable is dynamic; put values with variables in double \
             quotes, or write the program name directly",
        )?;
        if options && value == "--" {
            options = false;
        } else if options && matches!(value, "-i" | "--ignore-environment" | "-" | "-0" | "--null")
        {
            // These change the environment or its display, not the utility's policy identity.
        } else if options && matches!(value, "-u" | "--unset" | "-C" | "--chdir") {
            index += 1;
            if arguments.get(index).and_then(static_value).is_none() {
                return Err(
                    "env option requires a static value; pass a fixed name or directory to `-u`/`-C`, \
                     or run `cd` before the command",
                );
            }
        } else if options && (value.starts_with("--unset=") || value.starts_with("--chdir=")) {
            // The option value occupies the same argv word.
        } else if options && value.starts_with('-') {
            return Err(
                "unsupported env option; use only `-i`, `-u NAME`, `-C DIR`, `--`, and \
                 `NAME=value` assignments, or put assignments directly before the command",
            );
        } else if let Some((name, value)) = assignment(value) {
            has_assignments = true;
            inert_assignments &= is_inert(name, value);
            options = false;
        } else {
            break;
        }
        index += 1;
    }
    Ok(Utility {
        executable_index: index,
        has_assignments,
        inert_assignments,
    })
}

/// Whether a word is `NAME=` and an unknown value that stays in this word.
fn is_unknown_assignment(word: &ShellWord) -> bool {
    matches!(
        word,
        ShellWord::Dynamic {
            shape: ShellArgumentShape::One { prefix, .. },
            ..
        } if assignment(prefix).is_some()
    )
}

fn assignment(value: &str) -> Option<(&str, &str)> {
    let (name, value) = value.split_once('=')?;
    let mut chars = name.chars();
    (chars
        .next()
        .is_some_and(|ch| ch == '_' || ch.is_ascii_alphabetic())
        && chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric()))
    .then_some((name, value))
}
