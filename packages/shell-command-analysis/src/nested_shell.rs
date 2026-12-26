//! The script that a command such as `sh -c '…'` gives to a shell.

use bcode_shell_command_analysis_models::ShellArgumentShape;
use brush_parser::word::{WordPiece, WordPieceWithSource};

/// Shells whose `-c` script is read as the dialect that this crate analyzes.
const ANALYZED_SHELLS: &[&str] = &["sh", "bash", "rbash", "dash", "ash", "ksh", "mksh"];

/// Shells with a language of their own, whose `-c` script is not analyzed.
const OTHER_SHELLS: &[&str] = &["zsh", "fish", "csh", "tcsh"];

/// Commands that run the command in their arguments.
const LAUNCHERS: &[&str] = &["env", "command", "exec", "busybox"];

/// Long options, which Bash accepts with one dash or two, that take the next word as a value.
const LONG_OPTIONS_WITH_VALUE: &[&str] = &["rcfile", "init-file"];

/// Long options that stand alone.
const LONG_OPTIONS: &[&str] = &[
    "debug",
    "debugger",
    "dump-po-strings",
    "dump-strings",
    "help",
    "login",
    "noediting",
    "noprofile",
    "norc",
    "posix",
    "pretty-print",
    "protected",
    "restricted",
    "verbose",
    "version",
    "wordexp",
];

/// One word of a command as the program receives it.
pub enum Argument {
    /// The exact value.
    Literal(String),
    /// A value that depends on an expansion.
    Unknown(ShellArgumentShape),
}

/// What a command hands to a shell as its program text.
#[derive(Debug, PartialEq, Eq)]
pub enum Script {
    /// No `-c` script.
    None,
    /// A fixed script.
    Fixed(String),
    /// A script, or a place for one, that is not known.
    Unknown,
}

/// The exact value of a word without expansions, or `None`.
pub fn literal(pieces: &[WordPieceWithSource], quoted: bool) -> Option<String> {
    let mut value = String::new();
    for piece in pieces {
        match &piece.piece {
            WordPiece::Text(text) if quoted => value.push_str(&text.replace("\\\n", "")),
            WordPiece::Text(text) if !text.contains(['*', '?', '[', '{']) => value.push_str(text),
            WordPiece::SingleQuotedText(text) => value.push_str(text),
            WordPiece::EscapeSequence(text) if text == "\\\n" => {}
            WordPiece::EscapeSequence(text) => value.push_str(text.strip_prefix('\\')?),
            WordPiece::DoubleQuotedSequence(nested) => value.push_str(&literal(nested, true)?),
            _ => return None,
        }
    }
    Some(value)
}

/// Find the `-c` script of a command, also behind a launcher such as `env`.
pub fn script(executable: &str, arguments: &[Argument]) -> Script {
    let name = basename(executable);
    if LAUNCHERS.contains(&name) {
        // Launcher options can take a value that reads like a shell, so every place counts.
        return arguments
            .iter()
            .enumerate()
            .filter_map(|(index, argument)| match argument {
                Argument::Literal(value) => {
                    Some(shell_script(basename(value), &arguments[index + 1..]))
                }
                Argument::Unknown(_) => None,
            })
            .find(|script| *script != Script::None)
            .unwrap_or(Script::None);
    }
    shell_script(name, arguments)
}

fn basename(value: &str) -> &str {
    value.rsplit('/').next().unwrap_or(value)
}

fn shell_script(shell: &str, arguments: &[Argument]) -> Script {
    let analyzed = ANALYZED_SHELLS.contains(&shell);
    if !analyzed && !OTHER_SHELLS.contains(&shell) {
        return Script::None;
    }
    let mut index = 0;
    let mut command = false;
    while let Some(argument) = arguments.get(index) {
        let value = match argument {
            Argument::Literal(value) => value.as_str(),
            // The word after `-c` and its options is the script itself.
            Argument::Unknown(_) if command => return Script::Unknown,
            Argument::Unknown(shape) => {
                return if can_be_option(shape) && index + 1 < arguments.len() {
                    Script::Unknown
                } else {
                    Script::None
                };
            }
        };
        if matches!(value, "-" | "--") {
            index += 1;
            break;
        }
        let Some(option) = value.strip_prefix(['-', '+']) else {
            break;
        };
        index += 1;
        let long = option.strip_prefix('-').unwrap_or(option);
        let values = if LONG_OPTIONS_WITH_VALUE.contains(&long) {
            1
        } else if LONG_OPTIONS.contains(&long) || option.starts_with('-') {
            0
        } else {
            command |= option.contains('c');
            option.matches(['o', 'O']).count()
        };
        for _ in 0..values {
            // A value that can be no word or several moves every word after it.
            if let Some(Argument::Unknown(
                ShellArgumentShape::Many | ShellArgumentShape::Paths { .. },
            )) = arguments.get(index)
            {
                return Script::Unknown;
            }
            index += 1;
        }
    }
    if !command {
        return Script::None;
    }
    match arguments.get(index) {
        Some(Argument::Literal(script)) if analyzed => Script::Fixed(script.clone()),
        Some(_) => Script::Unknown,
        None => Script::None,
    }
}

/// Whether an unknown word can be an option such as `-c`.
fn can_be_option(shape: &ShellArgumentShape) -> bool {
    match shape {
        ShellArgumentShape::One { prefix, suffix } => {
            (prefix.is_empty() || prefix.starts_with(['-', '+']))
                && suffix
                    .chars()
                    .all(|character| character.is_ascii_alphabetic() || character == '-')
        }
        ShellArgumentShape::Paths { prefix } => prefix.starts_with(['-', '+']),
        ShellArgumentShape::Many => true,
    }
}
