//! What a program puts into its variables, as far as its text tells.
//!
//! The outer shell puts the value of `$directory` into `bash -c "cd $directory && ls"` before the
//! inner one reads it, so a value can be code. `bash "$file" argument` runs the argument when the
//! value is `-c`. Both are judged when that cannot be: every value that the program gives the
//! variable is harmless, or it gives none and the value comes from the environment.
//!
//! The assignments are collected while the parsed program is walked. A harmless value is literal
//! plain text, a number, or the path that `mktemp` prints. Any other is unknown, also that of
//! another variable, and so is every variable when the program can set one whose name is unknown.

use super::{Adapter, argument_shape, literal, nested_shell, parse};
use bcode_shell_command_analysis_models::{ShellAnalysisError, ShellArgumentShape};
use brush_parser::ast;
use brush_parser::word::{
    Parameter, ParameterExpr, SpecialParameter, WordPiece, WordPieceWithSource,
};
use brush_parser::{ParserOptions, Token, tokenize_str};
use literal::EXPANSION;
use std::collections::BTreeMap;

type Pieces = [WordPieceWithSource];

/// The command whose result is taken as known, so that no function may have its name.
pub const KNOWN_COMMAND: &str = "mktemp";

/// Variables whose value a shell expands when it uses them.
const EXPANDED_VARIABLES: &[&str] = &["PS4", "BASH_ENV", "ENV"];

/// The variable that defines aliases.
const ALIASES: &str = "BASH_ALIASES";

/// Variables that the shell itself sets to text of the program, its input or its commands, or
/// that hold more than plain text from the start.
const SET_BY_SHELL: &[&str] = &[
    "_", "REPLY", "MAPFILE", "OPTARG", "COPROC", "DIRSTACK", "FUNCNAME", "IFS", "PS0", "PS1",
    "PS2", "PS3", "PS4",
];

/// Beginnings of the names of more such variables.
const SET_BY_SHELL_PREFIXES: &[&str] = &["BASH_", "COMP_", "READLINE_"];

/// Builtins that set the variables that their arguments name before a `=`.
const DECLARERS: &[&str] = &["declare", "typeset", "local", "export", "readonly"];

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

fn options(builtin: &str) -> Option<Options> {
    let (alone, with_value, with_name, operands) = match builtin {
        "read" => ("eErs", "dinNptu", "a", true),
        "mapfile" | "readarray" => ("t", "dnOsuCc", "", true),
        "printf" => ("", "", "v", false),
        "compgen" => ("abcdefgjksuv", "oAGWFCXPS", "V", false),
        _ => return None,
    };
    Some(Options {
        alone,
        with_value,
        with_name,
        operands,
    })
}

/// What is known of one value, or of all values of a variable.
#[derive(Clone, Copy)]
struct Value {
    /// It is text that no shell reads as anything but a part of one word.
    plain: bool,
    /// It cannot be an option of a shell, such as `-c`.
    no_option: bool,
    /// It holds only when the program does not set `TMPDIR`.
    temporary: bool,
}

const UNKNOWN: Value = Value {
    plain: false,
    no_option: false,
    temporary: false,
};

#[derive(Clone, Copy)]
enum Property {
    Plain,
    NoOption,
}

/// The variables that a program sets.
#[derive(Default)]
pub struct Variables {
    names: BTreeMap<String, Value>,
    /// Whether the program can set a variable whose name is not known.
    any: bool,
    /// Whether it sets `IFS` to something, so that plain text can become several words.
    splits: bool,
    /// Whether every variable counts as harmless, for the walk that collects them.
    trusted: bool,
}

impl Variables {
    /// Those for the walk that collects the variables, which has to reach every script.
    pub fn trusted() -> Self {
        Self {
            trusted: true,
            ..Self::default()
        }
    }

    pub fn append(&mut self, other: Self) {
        self.any |= other.any;
        self.splits |= other.splits;
        for (name, value) in other.names {
            self.set(name, value);
        }
    }

    fn set(&mut self, name: String, value: Value) {
        self.names
            .entry(name)
            .and_modify(|all| {
                all.plain &= value.plain;
                all.no_option &= value.no_option;
                all.temporary |= value.temporary;
            })
            .or_insert(value);
    }

    /// Whether every value that the program gives the variable has the property.
    fn holds(&self, name: &str, property: Property) -> bool {
        if self.trusted {
            return true;
        }
        let set_by_shell = SET_BY_SHELL.contains(&name)
            || SET_BY_SHELL_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix));
        !self.any
            && !set_by_shell
            && self.names.get(name).is_none_or(|value| {
                (match property {
                    Property::Plain => value.plain,
                    Property::NoOption => value.no_option,
                }) && !(value.temporary && self.names.contains_key("TMPDIR"))
            })
    }

    /// The script that `pieces` make, with each variable written so that the inner shell reads
    /// its value as data. `None` means that a part of the script is not known.
    pub fn script(&self, pieces: &Pieces, quoted: bool) -> Option<String> {
        let mut parts = Vec::new();
        self.parts(pieces, quoted, &mut parts)?;
        let marked = parts
            .iter()
            .map(|part| match part {
                Part::Literal(text) => text.as_str(),
                Part::Expansion(_) => MARK,
            })
            .collect::<String>();
        let expansions = parts.iter().filter_map(|part| match part {
            Part::Literal(_) => None,
            Part::Expansion(expansion) => Some(expansion),
        });
        let count = expansions.clone().count();
        if count == 0 {
            return Some(marked);
        }
        let mut places = Vec::new();
        quotes_around_marks(&marked, &mut places)?;
        if places.len() != count || marked.matches(MARK).count() != count {
            return None;
        }
        let mut rest = marked.split(MARK);
        let mut script = rest.next()?.to_owned();
        for ((expansion, quote), text) in expansions.zip(places).zip(rest) {
            match quote {
                Quote::Single => script.extend(["'\"", expansion, "\"'"]),
                // The value would become the name of a variable, or an escaped character.
                Quote::Other if script.ends_with(['$', '\\']) => return None,
                Quote::Other => script.push_str(expansion),
            }
            script.push_str(text);
        }
        Some(script)
    }

    /// Take a word apart into literal text and expansions with harmless values, or `None`.
    fn parts(&self, pieces: &Pieces, quoted: bool, parts: &mut Vec<Part>) -> Option<()> {
        for piece in pieces {
            parts.push(match &piece.piece {
                WordPiece::DoubleQuotedSequence(nested) => {
                    self.parts(nested, true, parts)?;
                    continue;
                }
                WordPiece::ParameterExpansion(expression) if quoted => {
                    Part::Expansion(if let Some(parameter) = number(expression) {
                        format!("${parameter}")
                    } else {
                        let name = variable(expression)
                            .filter(|name| self.holds(name, Property::Plain))?;
                        format!("${{{name}}}")
                    })
                }
                WordPiece::ArithmeticExpression(expression) => {
                    Part::Expansion(format!("$(({}))", expression.value))
                }
                _ => Part::Literal(literal::value(std::slice::from_ref(piece), quoted)?),
            });
        }
        Some(())
    }

    /// Whether a word is one variable in double quotes that cannot be an option of a shell.
    pub fn is_no_option(&self, pieces: &Pieces) -> bool {
        let [piece] = pieces else {
            return false;
        };
        let WordPiece::DoubleQuotedSequence(nested) = &piece.piece else {
            return false;
        };
        matches!(
            nested.as_slice(),
            [WordPieceWithSource { piece: WordPiece::ParameterExpansion(expression), .. }]
                if variable(expression).is_some_and(|name| self.holds(name, Property::NoOption))
        )
    }

    /// The word with each unquoted variable that holds plain text in double quotes. The shell
    /// makes one word of it with and without them.
    pub fn quote_plain(&self, pieces: &Pieces) -> Vec<WordPieceWithSource> {
        pieces
            .iter()
            .map(|piece| match &piece.piece {
                WordPiece::ParameterExpansion(expression)
                    if !self.splits
                        && variable(expression)
                            .is_some_and(|name| self.holds(name, Property::Plain)) =>
                {
                    WordPieceWithSource {
                        piece: WordPiece::DoubleQuotedSequence(vec![piece.clone()]),
                        ..piece.clone()
                    }
                }
                _ => piece.clone(),
            })
            .collect()
    }

    /// Whether a word can be several, or none.
    fn is_several(&self, pieces: &Pieces) -> bool {
        !matches!(
            argument_shape::shape(&self.quote_plain(pieces)),
            ShellArgumentShape::One { .. }
        )
    }
}

enum Part {
    Literal(String),
    Expansion(String),
}

/// Stands for an expansion while the quotes around it are looked up.
const MARK: &str = "\u{e000}";

#[derive(Clone, Copy)]
enum Quote {
    Single,
    Other,
}

/// Collect the quotes that a shell reads around each mark of a script. One in another place than
/// text, such as a comment or the name of a variable, is left out.
fn quotes_around_marks(script: &str, quotes: &mut Vec<Quote>) -> Option<()> {
    for token in tokenize_str(script).ok()? {
        match token {
            // A here-document has quotes of its own.
            Token::Operator(operator, _) if operator.starts_with("<<") && operator != "<<<" => {
                return None;
            }
            Token::Word(word, _) if word.contains(MARK) => {
                let pieces =
                    super::word_pieces::parse(&word, false, &ParserOptions::default()).ok()?;
                quotes_in_word(&pieces, quotes)?;
            }
            Token::Operator(..) | Token::Word(..) => {}
        }
    }
    Some(())
}

fn quotes_in_word(pieces: &Pieces, quotes: &mut Vec<Quote>) -> Option<()> {
    for piece in pieces {
        let (text, quote) = match &piece.piece {
            WordPiece::Text(text) => (text, Quote::Other),
            WordPiece::SingleQuotedText(text) => (text, Quote::Single),
            WordPiece::ArithmeticExpression(expression) => (&expression.value, Quote::Other),
            WordPiece::DoubleQuotedSequence(nested) => {
                quotes_in_word(nested, quotes)?;
                continue;
            }
            WordPiece::CommandSubstitution(script) => {
                quotes_around_marks(script, quotes)?;
                continue;
            }
            _ => continue,
        };
        quotes.extend(text.matches(MARK).map(|_| quote));
    }
    Some(())
}

/// The variable that an expansion gives the value of, or else a default that is plain text.
fn variable(expression: &ParameterExpr) -> Option<&str> {
    match expression {
        ParameterExpr::Parameter {
            parameter: Parameter::Named(name),
            indirect: false,
        } => Some(name),
        ParameterExpr::UseDefaultValues {
            parameter: Parameter::Named(name),
            indirect: false,
            default_value,
            ..
        } if default_value
            .as_deref()
            .is_none_or(|default| is_plain_text(default) && !default.starts_with(['-', '+'])) =>
        {
            Some(name)
        }
        _ => None,
    }
}

/// The special parameter that an expansion gives the value of, when that is a number or empty.
const fn number(expression: &ParameterExpr) -> Option<char> {
    let ParameterExpr::Parameter {
        parameter: Parameter::Special(parameter),
        indirect: false,
    } = expression
    else {
        return None;
    };
    match parameter {
        SpecialParameter::PositionalParameterCount => Some('#'),
        SpecialParameter::LastExitStatus => Some('?'),
        SpecialParameter::ProcessId => Some('$'),
        SpecialParameter::LastBackgroundProcessId => Some('!'),
        _ => None,
    }
}

/// Whether no shell reads anything but one word in this text.
fn is_plain_text(text: &str) -> bool {
    text.bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"_-./:@%+,=~".contains(&byte))
}

/// Whether a word is plain text and numbers. An unquoted `~` can become a directory.
fn is_plain(pieces: &Pieces, quoted: bool) -> bool {
    pieces.iter().all(|piece| match &piece.piece {
        WordPiece::Text(text) => is_plain_text(text) && (quoted || !text.contains('~')),
        WordPiece::DoubleQuotedSequence(nested) => is_plain(nested, true),
        WordPiece::ArithmeticExpression(_) => true,
        WordPiece::ParameterExpansion(expression) => number(expression).is_some(),
        _ => literal::value(std::slice::from_ref(piece), quoted)
            .is_some_and(|text| is_plain_text(&text)),
    })
}

/// Whether text with a mark for each expansion cannot be an option of a shell.
fn is_no_option_text(text: &str) -> bool {
    let shape = ShellArgumentShape::One {
        prefix: text.split(EXPANSION).next().unwrap_or_default().to_owned(),
        suffix: text.rsplit(EXPANSION).next().unwrap_or_default().to_owned(),
    };
    !nested_shell::can_be_option(&shape)
}

/// Whether a word is `{1..3}` or `{01..10..2}`.
fn is_number_range(text: &str) -> bool {
    text.strip_prefix('{')
        .and_then(|text| text.strip_suffix('}'))
        .is_some_and(|range| {
            range.contains("..")
                && range
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || matches!(byte, b'-' | b'.'))
        })
}

/// Whether every file that matches a pattern such as `tests/*.sh` has a character in its name that
/// no option has.
fn is_path_pattern(text: &str) -> bool {
    !text.starts_with(['-', '+'])
        && is_plain_text(&text.replace(['*', '?'], ""))
        && text.contains(|character: char| {
            character.is_ascii_digit() || matches!(character, '.' | '/' | '_')
        })
}

/// Whether a word is plain text apart from `$TMPDIR`.
fn is_plain_template(pieces: &Pieces, quoted: bool) -> bool {
    pieces.iter().all(|piece| match &piece.piece {
        WordPiece::DoubleQuotedSequence(nested) => is_plain_template(nested, true),
        WordPiece::ParameterExpansion(expression) => variable(expression) == Some("TMPDIR"),
        _ => is_plain(std::slice::from_ref(piece), quoted),
    })
}

/// Whether the text of a name has no expansion or escape in it.
fn is_fixed(name: &str) -> bool {
    !name.contains([EXPANSION, '\\'])
}

/// Whether text with a mark for each expansion can be `-v` or `-vname`.
fn can_be_flag(text: &str) -> bool {
    text.starts_with(EXPANSION)
        && text
            .replace(EXPANSION, "")
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_[]".contains(&byte))
}

/// Whether text with a mark for each expansion can be this name.
fn can_be(text: &str, name: &str) -> bool {
    let mut parts = text.split(EXPANSION);
    let first = parts.next().unwrap_or_default();
    parts.next_back().map_or(text == name, |last| {
        name.len() >= first.len() + last.len() && name.starts_with(first) && name.ends_with(last)
    })
}

/// The name in `name`, `name[subscript]` and `name+`, and whether it is the whole.
fn base_name(text: &str) -> (&str, bool) {
    let name = text.strip_suffix('+').unwrap_or(text);
    name.split_once('[')
        .map_or((name, true), |(name, _)| (name, false))
}

/// One value that the program gives a variable.
struct Assigned {
    value: Value,
    is_empty: bool,
    code: Code,
}

/// What a shell that expands a value finds in it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Code {
    /// Nothing but fixed text and harmless values.
    None,
    /// Something that is not known.
    Unknown,
    /// A substitution.
    Substitution,
}

impl Assigned {
    const fn unknown(value: Value) -> Self {
        Self {
            value,
            is_empty: false,
            code: Code::Unknown,
        }
    }
}

impl Adapter<'_> {
    /// Look at the value in `word`, which can be a whole `name=value` with this text of the value.
    fn value(&self, word: &Pieces, text: &str, quoted: bool) -> Assigned {
        let temporary = self.is_temporary(word);
        Assigned {
            value: Value {
                plain: temporary || is_plain(word, quoted),
                no_option: temporary || is_no_option_text(text),
                temporary,
            },
            is_empty: text.is_empty(),
            code: if literal::has_substitution(text) {
                Code::Substitution
            } else if self.known.parts(word, true, &mut Vec::new()).is_some() {
                Code::None
            } else {
                Code::Unknown
            },
        }
    }

    /// Whether a word is `$(mktemp …)` with fixed arguments. `$TMPDIR` can be in them.
    fn is_temporary(&self, word: &Pieces) -> bool {
        let source = match word {
            [piece] => match &piece.piece {
                WordPiece::DoubleQuotedSequence(nested) => return self.is_temporary(nested),
                WordPiece::CommandSubstitution(source) => source,
                _ => return false,
            },
            _ => return false,
        };
        let Ok(program) = parse(self.request.dialect, source, &self.options) else {
            return false;
        };
        let [ast::CompoundList(items)] = program.complete_commands.as_slice() else {
            return false;
        };
        let [ast::CompoundListItem(list, ast::SeparatorOperator::Sequence)] = items.as_slice()
        else {
            return false;
        };
        let [ast::Command::Simple(command)] = list.first.seq.as_slice() else {
            return false;
        };
        list.additional.is_empty()
            && command.prefix.is_none()
            && command
                .word_or_name
                .as_ref()
                .is_some_and(|name| name.value == KNOWN_COMMAND)
            && command
                .suffix
                .iter()
                .flat_map(|suffix| &suffix.0)
                .all(|item| match item {
                    ast::CommandPrefixOrSuffixItem::Word(word) => {
                        self.pieces(&word.value, false).is_ok_and(|pieces| {
                            // After `--`, the path can begin with a dash. The other two print text.
                            let text = literal::rendered(&pieces);
                            text != "--"
                                && !text.starts_with("--h")
                                && !text.starts_with("--v")
                                && is_plain_template(&pieces, false)
                        })
                    }
                    _ => false,
                })
    }

    /// Note one value of a variable, or a part to `append` to it.
    fn assign(&mut self, name: &str, assigned: &Assigned, append: bool) {
        let code = match assigned.code {
            // Two harmless parts can be a substitution together.
            Code::None if append && !assigned.value.plain => Code::Substitution,
            code => code,
        };
        if name == ALIASES {
            self.mark_unsupported("alias_definition", None);
        } else if EXPANDED_VARIABLES.contains(&name)
            // Many programs use `ENV` for something else, and only an interactive shell expands
            // it, so its value may be unknown.
            && (code == Code::Substitution || (code == Code::Unknown && name != "ENV"))
        {
            self.mark_unsupported("substitution_in_expanded_variable", None);
        }
        self.variables.splits |= name == "IFS" && !assigned.is_empty;
        self.variables.set(name.to_owned(), assigned.value);
    }

    /// Note an assignment before a command or one that an argument reads like.
    pub(super) fn assignment_value(
        &mut self,
        assignment: &ast::Assignment,
    ) -> Result<(), ShellAnalysisError> {
        match (&assignment.name, &assignment.value) {
            (ast::AssignmentName::VariableName(name), ast::AssignmentValue::Scalar(word)) => {
                let pieces = self.pieces(&word.value, false)?;
                let assigned = self.value(&pieces, &literal::rendered(&pieces), false);
                self.assign(name, &assigned, assignment.append);
            }
            (
                ast::AssignmentName::VariableName(name)
                | ast::AssignmentName::ArrayElementName(name, _),
                _,
            ) => self.assign(name, &Assigned::unknown(UNKNOWN), false),
        }
        Ok(())
    }

    /// Note the default of `${name:=default}`.
    pub(super) fn assigned_default(
        &mut self,
        name: &str,
        default: &str,
        quoted: bool,
    ) -> Result<(), ShellAnalysisError> {
        let pieces = self.pieces(default, quoted)?;
        let assigned = self.value(&pieces, &literal::rendered(&pieces), quoted);
        self.assign(name, &assigned, false);
        Ok(())
    }

    /// Note a variable whose name is not known.
    pub(super) const fn assigned_by_reference(&mut self) {
        self.variables.any = true;
    }

    /// Note the values of a loop.
    pub(super) fn loop_values(
        &mut self,
        command: &ast::ForClauseCommand,
    ) -> Result<(), ShellAnalysisError> {
        let name = &command.variable_name;
        let Some(words) = &command.values else {
            self.assign(name, &Assigned::unknown(UNKNOWN), false);
            return Ok(());
        };
        for word in words {
            let pieces = self.pieces(&word.value, false)?;
            let text = literal::rendered(&pieces);
            let assigned = if matches!(
                argument_shape::shape(&pieces),
                ShellArgumentShape::One { .. }
            ) {
                self.value(&pieces, &text, false)
            } else {
                let is_text = pieces
                    .iter()
                    .all(|piece| matches!(piece.piece, WordPiece::Text(_)));
                let is_range = is_text && is_number_range(&text);
                Assigned::unknown(Value {
                    plain: is_range,
                    no_option: is_range || (is_text && is_path_pattern(&text)),
                    temporary: false,
                })
            };
            self.assign(name, &assigned, false);
        }
        Ok(())
    }

    /// Note the variables that the arguments of a builtin set.
    pub(super) fn assigning_builtin(
        &mut self,
        command: &ast::SimpleCommand,
        executable: &ast::Word,
    ) -> Result<(), ShellAnalysisError> {
        let mut words = vec![self.pieces(&executable.value, false)?];
        for item in command.suffix.iter().flat_map(|suffix| &suffix.0) {
            match item {
                ast::CommandPrefixOrSuffixItem::Word(word) => {
                    words.push(self.pieces(&word.value, false)?);
                }
                // The value stays in its word, and is noted with the other assignments.
                ast::CommandPrefixOrSuffixItem::AssignmentWord(..)
                | ast::CommandPrefixOrSuffixItem::IoRedirect(_) => {}
                ast::CommandPrefixOrSuffixItem::ProcessSubstitution(..) => words.push(Vec::new()),
            }
        }
        let mut words = words.as_slice();
        while let [name, rest @ ..] = words {
            words = rest;
            let name = literal::rendered(name);
            match name.as_str() {
                "command" | "builtin" => {
                    while let [option, rest @ ..] = words
                        && literal::rendered(option).starts_with('-')
                    {
                        words = rest;
                    }
                    continue;
                }
                "cd" | "pushd" | "popd" => {
                    for name in ["PWD", "OLDPWD"] {
                        self.assign(name, &Assigned::unknown(UNKNOWN), false);
                    }
                }
                "getopts" => {
                    let separator = words
                        .first()
                        .is_some_and(|word| literal::rendered(word) == "--");
                    let operands = &words[usize::from(separator)..];
                    if operands
                        .iter()
                        .take(2)
                        .any(|word| self.known.is_several(word))
                    {
                        self.unknown_name("\0");
                    } else if let Some(name) = operands.get(1) {
                        self.named(name, &literal::rendered(name));
                    }
                }
                name if DECLARERS.contains(&name) => self.declared(name, words),
                name => {
                    if let Some(options) = options(name) {
                        self.named_by_arguments(&options, words);
                    }
                }
            }
            break;
        }
        Ok(())
    }

    /// Note the variables that `declare`, `export` and the like set.
    fn declared(&mut self, builtin: &str, words: &[Vec<WordPieceWithSource>]) {
        // Any name can be a value of a reference later on.
        let refers = !matches!(builtin, "export" | "readonly")
            && words.iter().any(|word| {
                let text = literal::rendered(word);
                text.starts_with('-') && text.contains(['n', EXPANSION])
            });
        if refers {
            self.unknown_name("\0");
        }
        for word in words {
            self.declared_word(word);
        }
    }

    /// Note `name=value` in one word of a command that takes such words.
    pub(super) fn declared_word(&mut self, word: &Pieces) {
        let text = literal::rendered(word);
        let (name, value) = text
            .split_once('=')
            .map_or((text.as_str(), None), |(name, value)| (name, Some(value)));
        let (base, is_whole) = base_name(name);
        // The environment hands functions to Bash in this form.
        if name.starts_with("BASH_FUNC_") || value.is_some_and(|value| value.starts_with("() {")) {
            self.mark_unsupported("exported_function", None);
        }
        if name.starts_with('-') && !name.contains(EXPANSION) {
            return;
        }
        if self.known.is_several(word) || !is_fixed(base) {
            self.unknown_name(if self.known.is_several(word) {
                "\0"
            } else {
                base
            });
        } else if let Some(value) = value {
            let assigned = if is_whole {
                self.value(word, value, false)
            } else {
                Assigned::unknown(UNKNOWN)
            };
            self.assign(base, &assigned, name.ends_with('+'));
        }
    }

    /// Note a word that is not fixed and stands before the command of `env`.
    pub(super) fn env_value(&mut self, word: &Pieces, shape: &ShellArgumentShape) {
        if matches!(shape, ShellArgumentShape::One { .. }) {
            if literal::rendered(word).contains('=') {
                self.declared_word(word);
            }
        } else {
            // The policy does not take such a word.
            self.variables.any = true;
        }
    }

    /// Note the names among the arguments of a builtin such as `read`.
    fn named_by_arguments(&mut self, options: &Options, words: &[Vec<WordPieceWithSource>]) {
        let mut words = words.iter();
        while let Some(word) = words.next() {
            let text = literal::rendered(word);
            let is_operand = !text.starts_with('-') || text == "-";
            if is_operand && !options.operands {
                // A format can be `-v` when a name can follow it.
                if can_be_flag(&text) && words.len() > 0 && !self.known.is_no_option(word) {
                    self.unknown_name("\0");
                }
                return;
            }
            if self.known.is_several(word) {
                self.unknown_name("\0");
                return;
            }
            if is_operand || text == "--" {
                if is_operand {
                    self.named(word, &text);
                }
                if options.operands {
                    for word in words {
                        self.named(word, &literal::rendered(word));
                    }
                }
                return;
            }
            for (index, option) in text.char_indices().skip(1) {
                if options.alone.contains(option) {
                    continue;
                }
                if option == EXPANSION {
                    self.unknown_name("\0");
                }
                let is_name = options.with_name.contains(option);
                if !is_name && !options.with_value.contains(option) {
                    break;
                }
                let attached = &text[index + 1..];
                let (word, name) = if attached.is_empty() {
                    let Some(next) = words.next() else {
                        return;
                    };
                    (next, literal::rendered(next))
                } else {
                    (word, attached.to_owned())
                };
                if is_name {
                    self.named(word, &name);
                } else if self.known.is_several(word) {
                    self.unknown_name("\0");
                }
                break;
            }
        }
    }

    /// Note a variable that a builtin sets to a value of its own. The name is the text of a word
    /// or of its end.
    fn named(&mut self, word: &Pieces, name: &str) {
        let (base, _) = base_name(name);
        if self.known.is_several(word) {
            self.unknown_name("\0");
        } else if is_fixed(base) {
            self.assign(base, &Assigned::unknown(UNKNOWN), false);
        } else {
            self.unknown_name(base);
        }
    }

    /// Note a variable whose name is known only in part. One whose value is code makes the
    /// analysis incomplete.
    fn unknown_name(&mut self, name: &str) {
        self.variables.any = true;
        if EXPANDED_VARIABLES
            .iter()
            .chain([&ALIASES])
            .any(|variable| name.contains('\\') || can_be(name, variable))
        {
            self.mark_unsupported("unknown_variable_name", None);
        }
    }
}
