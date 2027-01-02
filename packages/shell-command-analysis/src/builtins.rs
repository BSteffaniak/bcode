//! The variables that a builtin sets because its arguments name them.
//!
//! The arguments are judged only when each of them has a form that is known exactly: it is one
//! word, an option is a fixed one that the builtin has, and a name is that of a variable. With
//! anything else the builtin can set every variable, also one whose value is code.

use super::{Adapter, argument_shape, literal, variables};
use bcode_shell_command_analysis_models::{ShellAnalysisError, ShellArgumentShape};
use brush_parser::ast;
use brush_parser::word::{WordPiece, WordPieceWithSource};
use literal::EXPANSION;

/// Builtins that set the variables that their arguments name before a `=`.
const DECLARERS: &[&str] = &["declare", "typeset", "local", "export", "readonly"];

/// Their options, without `-n` of all but `export`, which lets a variable stand for another one.
const DECLARER_OPTIONS: &str = "aAfFgiIlprtux";

/// Those with which the arguments name functions.
const OF_FUNCTIONS: [char; 2] = ['f', 'F'];

/// The options of a builtin that sets the variables that its arguments name.
struct Options {
    /// Those that stand alone.
    alone: &'static str,
    /// Those that take a value.
    with_value: &'static str,
    /// Those that take the name of a variable.
    with_name: &'static str,
    /// Whether the arguments after the options are names too.
    operands: bool,
}

const fn options(
    alone: &'static str,
    with_value: &'static str,
    with_name: &'static str,
    operands: bool,
) -> Options {
    Options {
        alone,
        with_value,
        with_name,
        operands,
    }
}

const READ: Options = options("eErs", "dinNptu", "a", true);
const MAPFILE: Options = options("t", "dnOsuCc", "", true);
const COMPGEN: Options = options("abcdefgjksuv", "oAGWFCXPS", "V", false);
const WAIT: Options = options("fn", "", "p", false);

/// One argument of a builtin.
struct Argument {
    pieces: Vec<WordPieceWithSource>,
    /// Its text with a mark for each part that is not known.
    text: String,
    /// Whether it is exactly one word. A variable without quotes can be none.
    is_one: bool,
    /// Whether the parser takes it for an assignment.
    is_assignment: bool,
}

impl Argument {
    fn new(pieces: Vec<WordPieceWithSource>, is_assignment: bool) -> Self {
        Self {
            text: literal::rendered(&pieces),
            is_one: matches!(
                argument_shape::shape(&pieces),
                ShellArgumentShape::One { .. }
            ),
            pieces,
            is_assignment,
        }
    }

    /// That for `<(command)`, a path.
    fn path() -> Self {
        Self {
            pieces: Vec::new(),
            text: format!("/{EXPANSION}"),
            is_one: true,
            is_assignment: false,
        }
    }

    /// The whole text, when all of it is known.
    fn fixed(&self) -> Option<&str> {
        (self.is_one && !self.text.contains(EXPANSION)).then_some(self.text.as_str())
    }
}

/// An argument with a form that is not known exactly.
struct Inexact;

/// Find the names among arguments. A name can have marks in it.
fn names<'a>(options: &Options, arguments: &'a [Argument]) -> Result<Vec<&'a str>, Inexact> {
    let mut names = Vec::new();
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.clone().next() {
        if !argument.is_one || argument.text.starts_with(EXPANSION) {
            return Err(Inexact);
        }
        let Some(letters) = argument.text.strip_prefix('-').filter(|it| !it.is_empty()) else {
            break;
        };
        arguments.next();
        if letters == "-" {
            break;
        }
        for (index, letter) in letters.char_indices() {
            if options.alone.contains(letter) {
                continue;
            }
            let is_name = options.with_name.contains(letter);
            if !is_name && !options.with_value.contains(letter) {
                return Err(Inexact);
            }
            let attached = &letters[index + letter.len_utf8()..];
            let value = if attached.is_empty() {
                let Some(next) = arguments.next() else {
                    return Ok(names);
                };
                if !next.is_one {
                    return Err(Inexact);
                }
                next.text.as_str()
            } else if attached.chars().all(|character| character == EXPANSION) {
                // When it is empty, the value is the next argument.
                return Err(Inexact);
            } else {
                attached
            };
            if is_name {
                names.push(value);
            }
            break;
        }
    }
    if options.operands {
        for argument in arguments {
            if !argument.is_one {
                return Err(Inexact);
            }
            names.push(&argument.text);
        }
    }
    Ok(names)
}

impl Adapter<'_> {
    /// Note the variables that the arguments of a builtin set.
    pub(super) fn assigning_builtin(
        &mut self,
        command: &ast::SimpleCommand,
        executable: &ast::Word,
        resolved_executable: Option<&str>,
    ) -> Result<(), ShellAnalysisError> {
        let mut first = Argument::new(self.pieces(&executable.value, false)?, false);
        if let Some(resolved) = resolved_executable
            && first.fixed().is_none()
        {
            resolved.clone_into(&mut first.text);
            first.is_one = true;
        }
        let mut words = vec![first];
        for item in command.suffix.iter().flat_map(|suffix| &suffix.0) {
            words.push(match item {
                ast::CommandPrefixOrSuffixItem::Word(word) => {
                    Argument::new(self.pieces(&word.value, false)?, false)
                }
                ast::CommandPrefixOrSuffixItem::AssignmentWord(_, word) => {
                    Argument::new(self.pieces(&word.value, false)?, true)
                }
                ast::CommandPrefixOrSuffixItem::ProcessSubstitution(..) => Argument::path(),
                ast::CommandPrefixOrSuffixItem::IoRedirect(_) => {
                    self.descriptor(&words);
                    continue;
                }
            });
        }
        let mut words = words.as_slice();
        // Only for a declaring builtin that is written as such, `name=$value` is one word.
        let mut is_direct = !self.options.sh_mode
            && words[0].text == executable.value
            && DECLARERS.contains(&words[0].text.as_str());
        while let [name, rest @ ..] = words {
            words = rest;
            if !matches!(name.text.as_str(), "command" | "builtin") {
                self.named_by(&name.text, words, is_direct);
                break;
            }
            is_direct = false;
            while let [option, rest @ ..] = words
                && let Some(letters) = option.text.strip_prefix('-')
            {
                // `command -v name` only tells what the name is.
                if letters.starts_with(['v', 'V']) {
                    return Ok(());
                }
                words = rest;
            }
            // The program is not known, or can be an option before it.
            if words.first().is_some_and(|name| name.fixed().is_none()) {
                self.unknown_name("");
            }
        }
        Ok(())
    }

    /// Note the variable of `{name}>file`, which gets the number of a descriptor. The parser takes
    /// it for a word before the redirection.
    fn descriptor(&mut self, words: &[Argument]) {
        let Some(word) = words.last() else {
            return;
        };
        let is_text = word.pieces.iter().all(|piece| {
            matches!(
                piece.piece,
                WordPiece::Text(_) | WordPiece::EscapeSequence(_)
            )
        });
        let name = word
            .text
            .strip_prefix('{')
            .and_then(|text| text.strip_suffix('}'))
            .map(|name| name.split('[').next().unwrap_or_default());
        if is_text && let Some(name) = name.filter(|name| variables::is_name(name)) {
            self.assign_unknown(name);
            // What follows is the command, and no argument.
            if words.len() == 1 {
                self.mark_unsupported("descriptor_before_command", None);
            }
        }
    }

    /// Note the variables that the builtin `name` sets.
    fn named_by(&mut self, name: &str, words: &[Argument], is_direct: bool) {
        let has_subscript = |word: &Argument| word.text.contains('[');
        let can_have_subscript = |word: &Argument| word.text.contains(['[', EXPANSION]);
        // Such a builtin evaluates the subscript as arithmetic, which can set `IFS`.
        self.variables.splits |= match name {
            "let" => true,
            "unset" => words.iter().any(can_have_subscript),
            "test" | "[" => {
                let is_evaluated = words.windows(2).any(|pair| {
                    pair[0].text.starts_with(['-', EXPANSION])
                        && matches!(pair[0].text.trim_start_matches(EXPANSION), "" | "-v")
                        && can_have_subscript(&pair[1])
                });
                self.evaluates_values |= is_evaluated;
                is_evaluated
            }
            "read" | "mapfile" | "readarray" | "printf" | "getopts" | "wait" => {
                words.iter().any(has_subscript)
            }
            name => DECLARERS.contains(&name) && words.iter().any(has_subscript),
        };
        match name {
            "cd" | "pushd" | "popd" => {
                self.assign_unknown("PWD");
                self.assign_unknown("OLDPWD");
            }
            "getopts" => self.option_name(words),
            "printf" => self.printed(words),
            // It sets nothing to a value, but which variable it takes away is not known.
            "unset" => {
                let mut any_dynamic = false;
                for word in words {
                    if let Some(fixed) = word.fixed() {
                        if !fixed.starts_with('-') {
                            self.definite.kill(fixed);
                        }
                    } else {
                        any_dynamic = true;
                    }
                }
                if any_dynamic {
                    self.definite.kill_all();
                    self.variables.any = true;
                }
            }
            "wait" => self.waited(words),
            name if DECLARERS.contains(&name) => self.declared(name, words, is_direct),
            name => {
                if let Some(options) = options_of(name) {
                    self.named(names(options, words));
                }
            }
        }
    }

    /// Note variables that a builtin sets to values of its own.
    fn named(&mut self, names: Result<Vec<&str>, Inexact>) {
        let Ok(names) = names else {
            self.unknown_name("");
            return;
        };
        for text in names {
            let end = text.find([EXPANSION, '[']).unwrap_or(text.len());
            let (name, rest) = text.split_at(end);
            if rest.starts_with(EXPANSION) {
                self.unknown_name(name);
            } else if variables::is_name(name) {
                self.assign_unknown(name);
            } else {
                self.unknown_name("");
            }
        }
    }

    /// Note the variables of `printf -v name format`.
    fn printed(&mut self, mut words: &[Argument]) {
        while let [option, rest @ ..] = words
            && !self.is_format(option, rest)
        {
            let Some(attached) = option.text.strip_prefix("-v").filter(|_| option.is_one) else {
                return self.unknown_name("");
            };
            words = rest;
            if attached.is_empty() {
                let [name, rest @ ..] = words else {
                    return;
                };
                self.named(if name.is_one {
                    Ok(vec![&name.text])
                } else {
                    Err(Inexact)
                });
                words = rest;
            } else {
                // An unknown part that is empty makes the next argument the name.
                self.named(if attached.starts_with(EXPANSION) {
                    Err(Inexact)
                } else {
                    Ok(vec![attached])
                });
            }
        }
    }

    /// Whether an argument of `printf` is no `-v`, so that no name follows.
    fn is_format(&self, word: &Argument, rest: &[Argument]) -> bool {
        let Some((beginning, end)) = word.text.split_once(EXPANSION) else {
            // Any other option is an error, as in `printf '---'`.
            return word.is_one && !word.text.starts_with("-v");
        };
        if !word.is_one || !beginning.is_empty() {
            return word.is_one && !beginning.starts_with('-');
        }
        // It can be `-v`, `-vname` or `-vname[subscript]`.
        let end = end.rsplit(EXPANSION).next().unwrap_or_default();
        let is_name_end = end.ends_with(']')
            || end
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
        rest.is_empty() || !is_name_end || self.known.is_no_option(&word.pieces)
    }

    /// Note the variable of `getopts options name`.
    fn option_name(&mut self, words: &[Argument]) {
        let words = match words {
            [separator, rest @ ..] if separator.text == "--" => rest,
            words => words,
        };
        let (options, name) = match words {
            [options, name, ..] => (options, name),
            // One of them can be several.
            _ if words.iter().all(|word| word.is_one) => return,
            _ => return self.unknown_name(""),
        };
        // An unknown word can be `--`, with the options and the name behind it.
        if !options.is_one
            || !name.is_one
            || options.text.starts_with('-')
            || (options.text.starts_with(EXPANSION) && words.len() > 2)
        {
            self.unknown_name("");
        } else {
            self.named(Ok(vec![&name.text]));
        }
    }

    /// Note the variable of `wait -p name`, which gets a number.
    fn waited(&mut self, words: &[Argument]) {
        let is_process = |word: &Argument| {
            word.fixed().is_some_and(|text| !text.starts_with('-'))
                || self
                    .known
                    .is_no_option(&self.known.quote_plain(&word.pieces))
                || variables::is_number(&word.pieces)
        };
        if words.iter().all(is_process) {
            return;
        }
        // Which variable it is does not matter for its value, but it can be `IFS`.
        if let Ok(names) = names(&WAIT, words) {
            self.named(Ok(names));
        } else {
            self.variables.any = true;
            self.variables.splits = true;
        }
    }

    /// Note the variables that `declare`, `export` and the like set.
    fn declared(&mut self, builtin: &str, words: &[Argument], is_direct: bool) {
        let mut are_options = true;
        for word in words {
            // The value stays in its word, and is noted with the other assignments.
            if is_direct && word.is_assignment {
                are_options = false;
                continue;
            }
            if !word.is_one {
                self.unknown_name("");
                return;
            }
            let text = word.text.as_str();
            if are_options && text == "--" {
                are_options = false;
                continue;
            }
            if are_options && let Some(letters) = text.strip_prefix(['-', '+']) {
                let is_known = |letter: char| {
                    DECLARER_OPTIONS.contains(letter) || (letter == 'n' && builtin == "export")
                };
                // `local -` keeps the options of the shell.
                if !letters.chars().all(is_known) {
                    self.unknown_name("");
                    return;
                }
                if text.starts_with('-') && letters.contains(OF_FUNCTIONS) {
                    return;
                }
                // Every value of an integer is arithmetic.
                self.variables.splits |= letters.contains('i');
                continue;
            }
            are_options = false;
            let name = text.split([EXPANSION, '[', '=']).next().unwrap_or_default();
            if variables::is_name(name.strip_suffix('+').unwrap_or(name)) {
                self.assignment_word(&word.pieces);
            } else {
                self.unknown_name("");
                return;
            }
        }
    }
}

/// Whether arguments that are added to a command can be names of variables to set.
pub fn takes_names(command: &str) -> bool {
    DECLARERS.contains(&command)
        || options_of(command).is_some()
        || matches!(
            command,
            "command" | "builtin" | "printf" | "getopts" | "let"
        )
}

fn options_of(builtin: &str) -> Option<&'static Options> {
    match builtin {
        "read" => Some(&READ),
        "mapfile" | "readarray" => Some(&MAPFILE),
        "compgen" => Some(&COMPGEN),
        _ => None,
    }
}
