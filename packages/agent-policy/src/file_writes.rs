//! The hard deny of common file-writing commands for an agent without the
//! file-editing tools.
//!
//! It only restricts: it can turn an allow or an ask into a deny, and nothing else. A command rule
//! that names the command keeps its action.

use crate::shell_subject::{Subject, literal};
use bcode_shell_command_analysis_models::{ShellArgumentShape, ShellWord};
use std::collections::BTreeMap;

/// The rule that a denial names.
pub const RULE: &str = "tools: no filesystem.write, filesystem.edit, filesystem.multi_edit or \
                        vim_edit.apply";

/// What allows a command that the rule denies.
pub const HINT: &str = "an agent without file-editing tools can run a command that writes files \
                        when a command rule names it, such as `mkdir *`";

/// Tools that change files.
const EDITING_TOOLS: &[&str] = &[
    "filesystem.write",
    "filesystem.edit",
    "filesystem.multi_edit",
    "vim_edit.apply",
];

/// Commands whose purpose is to create, change or remove files.
const WRITERS: &[&str] = &["tee", "touch", "cp", "mv", "rm", "mkdir"];

/// Whether a command writes files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Writes {
    No,
    /// It does if an argument that is not known turns out to be such an option.
    Possibly,
    Yes,
}

/// Whether the tool map of an agent enables tools, but none that changes files. The shell
/// equivalents of those are then denied too. An agent without a tool map says nothing about it.
pub fn denied(tools: &BTreeMap<String, bool>) -> bool {
    !tools.is_empty()
        && EDITING_TOOLS
            .iter()
            .all(|tool| tools.get(*tool) != Some(&true))
}

/// Whether a command rule names the file-writing command that `subject` is. For `sed`, it has to
/// name the option that makes it one.
pub fn is_named_by(subject: &Subject<'_>, pattern: &str) -> bool {
    let Some(name) = literal(&subject.executable).map(basename) else {
        return false;
    };
    let mut words = pattern
        .split_whitespace()
        .map(|word| word.trim_matches(['\'', '"']));
    words.any(|word| basename(word) == name)
        && (name != "sed"
            || words.any(|word| word.starts_with("-i") || word.starts_with("--in-place")))
}

fn basename(value: &str) -> &str {
    value.rsplit('/').next().unwrap_or(value)
}

/// Whether `subject`, taken by itself and without looking behind launchers, writes files.
pub fn writes(subject: &Subject<'_>) -> Writes {
    let Some(executable) = literal(&subject.executable) else {
        return Writes::No;
    };
    let name = basename(executable);
    if WRITERS.contains(&name) {
        Writes::Yes
    } else if name == "sed" {
        sed(subject.arguments)
    } else {
        Writes::No
    }
}

/// What one word of `sed` is to its option parser.
enum Word {
    /// The script or a file.
    Operand,
    /// An option that has its value or needs none.
    Option,
    /// An option whose value is the next word.
    TakesNext,
    /// `-i`, `--in-place` or a cluster with it.
    InPlace,
    /// Unknown, so it can be any of them.
    Unknown,
}

/// `sed -i` edits its files; without it, `sed` prints.
fn sed(arguments: &[ShellWord]) -> Writes {
    let mut writes = Writes::No;
    // Words that are a script or a file, and among them those that can also be one option.
    let (mut operands, mut unknown) = (0_usize, 0_usize);
    let mut has_script = false;
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        let word = match argument {
            ShellWord::Static { value, .. } if value == "--" => {
                operands += arguments.len();
                break;
            }
            ShellWord::Static { value, .. } => {
                has_script |= gives_script(value);
                sed_word(value, true)
            }
            ShellWord::Dynamic { shape, .. } => match shape {
                ShellArgumentShape::One { prefix, .. } => match sed_word(prefix, false) {
                    Word::Unknown if prefix.is_empty() => {
                        unknown += 1;
                        Word::Operand
                    }
                    word => word,
                },
                ShellArgumentShape::Paths { prefix } => sed_word(prefix, false),
                ShellArgumentShape::Many => Word::Unknown,
            },
        };
        match word {
            Word::Operand => operands += 1,
            Word::Option => {}
            Word::TakesNext => {
                if let Some(ShellWord::Dynamic {
                    shape: ShellArgumentShape::Many,
                    ..
                }) = arguments.next()
                {
                    writes = Writes::Possibly;
                }
            }
            Word::InPlace => return Writes::Yes,
            Word::Unknown => writes = Writes::Possibly,
        }
    }
    // An unknown word that turns out to be `-i` is no file, and without another file there is
    // nothing to edit.
    let files = operands.saturating_sub(usize::from(!has_script));
    if unknown > 0 && files > 1 {
        writes = Writes::Possibly;
    }
    writes
}

/// Whether an option gives the script, so that every operand is a file.
fn gives_script(option: &str) -> bool {
    option.strip_prefix("--").map_or_else(
        || {
            option.strip_prefix('-').is_some_and(|cluster| {
                cluster
                    .find(['e', 'f', 'l'])
                    .is_some_and(|index| !cluster[index..].starts_with('l'))
            })
        },
        |long| {
            let name = long.split('=').next().unwrap_or_default();
            !name.is_empty()
                && ["expression", "file"]
                    .iter()
                    .any(|full| full.starts_with(name))
        },
    )
}

/// Classify a word of `sed`, or with `complete` unset the literal beginning of one.
fn sed_word(value: &str, complete: bool) -> Word {
    let open = if complete {
        Word::Option
    } else {
        Word::Unknown
    };
    if let Some(option) = value.strip_prefix("--") {
        let (name, has_value) = option
            .split_once('=')
            .map_or((option, false), |(name, _)| (name, true));
        // GNU `sed` accepts a long option by any unambiguous beginning of its name.
        return if name.is_empty() {
            open
        } else if "in-place".starts_with(name) {
            Word::InPlace
        } else if complete
            && !has_value
            && ["expression", "file", "line-length"]
                .iter()
                .any(|option| option.starts_with(name))
        {
            Word::TakesNext
        } else {
            Word::Option
        };
    }
    let Some(cluster) = value.strip_prefix('-') else {
        return if value.is_empty() && !complete {
            open
        } else {
            Word::Operand
        };
    };
    for (index, option) in cluster.char_indices() {
        match option {
            // `-I` is the same option on BSD.
            'i' | 'I' => return Word::InPlace,
            // The rest of the word is the value of these, or else the next word.
            'e' | 'f' | 'l' => {
                return if index + 1 < cluster.len() || !complete {
                    Word::Option
                } else {
                    Word::TakesNext
                };
            }
            _ => {}
        }
    }
    open
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_shell_command_analysis::analyze;
    use bcode_shell_command_analysis_models::ShellAnalysisRequest;

    fn classify(source: &str) -> Writes {
        let analysis = analyze(&ShellAnalysisRequest::posix(source)).unwrap();
        writes(&crate::environment::effective_command(&analysis.commands[0]).unwrap())
    }

    #[test]
    fn sed_writes_only_in_place() {
        for (source, expected) in [
            ("sed -i s/a/b/ file", Writes::Yes),
            ("sed -i.bak s/a/b/ file", Writes::Yes),
            ("sed -Ei s/a/b/ file", Writes::Yes),
            ("sed -ni p file", Writes::Yes),
            ("sed -I '' s/a/b/ file", Writes::Yes),
            ("sed s/a/b/ file -i", Writes::Yes),
            ("sed -e s/a/b/ -i file", Writes::Yes),
            ("sed --in-place s/a/b/ file", Writes::Yes),
            ("sed --in-place=.bak s/a/b/ file", Writes::Yes),
            ("sed --in s/a/b/ file", Writes::Yes),
            ("sed -i\"$suffix\" s/a/b/ file", Writes::Yes),
            ("/usr/bin/sed -i s/a/b/ file", Writes::Yes),
            ("sed s/a/b/ \"$file\"", Writes::No),
            ("sed \"$script\" file", Writes::No),
            ("sed -n -e p \"$file\"", Writes::No),
            ("sed -n -e p \"$file\" file", Writes::Possibly),
            ("sed s/a/b/ \"$one\" \"$two\"", Writes::Possibly),
            ("sed s/a/b/ file \"$file\"", Writes::Possibly),
            ("sed s/a/b/ -- file \"$file\"", Writes::No),
            ("sed s/a/b/ $files", Writes::Possibly),
            ("sed -e s=a=b= -i.bak file", Writes::Yes),
            ("sed -n $lines", Writes::Possibly),
            ("sed -n -e $script file", Writes::Possibly),
            ("sed \"-n$option\" p file", Writes::Possibly),
            ("sed \"--$option\" p file", Writes::Possibly),
            ("sed s/a/b/ file", Writes::No),
            ("sed -n '1,5p' file", Writes::No),
            ("sed -e -i file", Writes::No),
            ("sed -es/i/a/ file", Writes::No),
            ("sed --expression -i file", Writes::No),
            ("sed --line-length=5 p file", Writes::No),
            ("sed -n p -- -i \"$file\"", Writes::No),
            ("sed -n p \"src/$file\" src/*.rs", Writes::No),
            ("sed -n -e \"$script\" file", Writes::No),
            ("sed", Writes::No),
        ] {
            assert_eq!(classify(source), expected, "{source}");
        }
    }
}
