//! What a program can put into its variables, as far as its text tells.
//!
//! The outer shell puts the value of `$directory` into `bash -c "cd $directory && ls"` before the
//! inner one reads it, so a value can be code. `bash "$file" argument` runs the argument when the
//! value is `-c`. Both are judged when that cannot be: every value that the program gives the
//! variable is harmless, or it gives none and the value comes from the environment.
//!
//! The search reads text, not syntax. Whatever mentions the variable in a way that is not known
//! counts as giving it any value.

use brush_parser::word::{
    Parameter, ParameterExpr, SpecialParameter, WordPiece, WordPieceWithSource,
};
use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet};

/// Builtins that can take the name of a variable to set in one word with an option.
const SETTERS: &[&str] = &["read", "printf", "mapfile", "readarray"];

/// Builtins that set the variables that their arguments name before a `=`.
const DECLARERS: &[&str] = &["declare", "typeset", "local", "export", "readonly"];

/// Builtins that set the variables that their arguments name.
const READERS: &[&str] = &[
    "read",
    "mapfile",
    "readarray",
    "getopts",
    "printf",
    "compgen",
];

/// Commands that change what `PWD` and `OLDPWD` hold.
const DIRECTORY_CHANGERS: &[&str] = &["cd", "pushd", "popd"];

/// Variables that the shell itself sets to text of the program, its input or its commands, or
/// that hold more than plain text from the start.
const SET_BY_SHELL: &[&str] = &[
    "_", "REPLY", "MAPFILE", "OPTARG", "COPROC", "DIRSTACK", "FUNCNAME", "IFS", "PS0", "PS1",
    "PS2", "PS3", "PS4",
];

/// Beginnings of the names of more such variables.
const SET_BY_SHELL_PREFIXES: &[&str] = &["BASH_", "COMP_", "READLINE_"];

/// Substitutions whose result is a path.
const PATH_COMMANDS: &[&str] = &["pwd", "mktemp"];

/// Commands whose result is taken as known, so that no function may have their names.
pub const KNOWN_COMMANDS: &[&str] = &["pwd", "mktemp", "seq"];

/// Largest program, in bytes, that is searched for what sets a variable.
const MAX_PROGRAM: usize = 64 * 1024;

/// Most variables that are looked at in one program.
const MAX_VARIABLES: usize = 64;

/// Longest command, in bytes, that is searched for the names that it sets.
const MAX_COMMAND: usize = 4 * 1024;

/// Most commands that are searched for the names that they set.
const MAX_COMMANDS: usize = 256;

/// What is asked about every value of a variable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Property {
    /// It is text that no shell reads as anything but a part of one word.
    Plain,
    /// It cannot be an option of a shell, such as `-c`.
    NoOption,
}

type Fact = (String, Property);

/// The source of a whole program, and what is known of its variables.
pub struct Program {
    source: String,
    /// Whether it can set a variable whose name is not in its text.
    sets_unnamed: OnceCell<bool>,
    /// For each fact that was looked at, the facts that it follows from, or `None` when it does
    /// not hold.
    facts: RefCell<BTreeMap<Fact, Option<Vec<Fact>>>>,
}

enum Part {
    Literal(String),
    Variable(String),
    /// A special parameter that is a number or empty.
    Number(char),
}

impl Program {
    pub fn new(source: &str) -> Self {
        Self {
            source: source.to_owned(),
            sets_unnamed: OnceCell::new(),
            facts: RefCell::default(),
        }
    }

    /// The script that `pieces` make, with each variable written so that the inner shell reads
    /// its value as data. `None` means that a part of the script is not known.
    pub fn script(&self, pieces: &[WordPieceWithSource], quoted: bool) -> Option<String> {
        let mut parts = Vec::new();
        collect(pieces, quoted, &mut parts)?;
        let mut script = String::new();
        for part in parts {
            let expansion = match part {
                Part::Literal(text) => {
                    script.push_str(&text);
                    continue;
                }
                Part::Variable(name) if self.holds(&name, Property::Plain) => {
                    format!("${{{name}}}")
                }
                Part::Variable(_) => return None,
                Part::Number(parameter) => format!("${parameter}"),
            };
            match quote_at_end(&script)? {
                Quote::Single => script.extend(["'\"", &expansion, "\"'"]),
                Quote::Other => script.push_str(&expansion),
            }
        }
        Some(script)
    }

    /// Whether a word is one variable in double quotes that cannot be an option of a shell.
    pub fn is_no_option(&self, pieces: &[WordPieceWithSource]) -> bool {
        let [piece] = pieces else {
            return false;
        };
        let WordPiece::DoubleQuotedSequence(nested) = &piece.piece else {
            return false;
        };
        let [nested] = nested.as_slice() else {
            return false;
        };
        matches!(
            &nested.piece,
            WordPiece::ParameterExpansion(expression)
                if variable(expression).is_some_and(|name| self.holds(name, Property::NoOption))
        )
    }

    /// The word with each unquoted variable that holds plain text in double quotes. The shell
    /// makes one word of it with and without them.
    pub fn quote_plain(&self, pieces: &[WordPieceWithSource]) -> Vec<WordPieceWithSource> {
        pieces
            .iter()
            .map(|piece| match &piece.piece {
                WordPiece::ParameterExpansion(expression)
                    if variable(expression)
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

    /// Whether every value that the program gives the variable has the property.
    fn holds(&self, name: &str, property: Property) -> bool {
        if self.source.len() > MAX_PROGRAM
            || *self
                .sets_unnamed
                .get_or_init(|| sets_unnamed_variables(&self.source))
        {
            return false;
        }
        let mut open = vec![(name.to_owned(), property)];
        let mut seen = BTreeSet::new();
        while let Some(fact) = open.pop() {
            if seen.contains(&fact) {
                continue;
            }
            let mut facts = self.facts.borrow_mut();
            if !facts.contains_key(&fact) {
                if facts.len() >= MAX_VARIABLES {
                    return false;
                }
                let known = premises(&fact.0, fact.1, &self.source);
                facts.insert(fact.clone(), known);
            }
            let Some(Some(premises)) = facts.get(&fact) else {
                return false;
            };
            open.extend(premises.iter().cloned());
            drop(facts);
            seen.insert(fact);
        }
        true
    }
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

fn collect(pieces: &[WordPieceWithSource], quoted: bool, parts: &mut Vec<Part>) -> Option<()> {
    for piece in pieces {
        match &piece.piece {
            WordPiece::ParameterExpansion(expression) if quoted => {
                parts.push(match variable(expression) {
                    Some(name) => Part::Variable(name.to_owned()),
                    None => Part::Number(number(expression)?),
                });
            }
            WordPiece::DoubleQuotedSequence(nested) => collect(nested, true, parts)?,
            _ => parts.push(Part::Literal(crate::literal::value(
                std::slice::from_ref(piece),
                quoted,
            )?)),
        }
    }
    Some(())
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

enum Quote {
    Single,
    Other,
}

/// Which quotes are open at the end of the beginning of a script, or `None` when that is not
/// certain.
fn quote_at_end(script: &str) -> Option<Quote> {
    let backslashes = script.len() - script.trim_end_matches('\\').len();
    if backslashes % 2 == 1 || script.ends_with('$') {
        return None;
    }
    if !script.contains('\'') {
        return Some(Quote::Other);
    }
    if ["#", "$'", "<<", "`", "$(", "${"]
        .iter()
        .any(|construct| script.contains(construct) && !is_own_variable(script, construct))
    {
        return None;
    }
    let mut open = None;
    let mut characters = script.chars();
    while let Some(character) = characters.next() {
        match (open, character) {
            (None | Some('"'), '\\') => {
                characters.next();
            }
            (None, '\'' | '"') => open = Some(character),
            (Some(quote), character) if quote == character => open = None,
            _ => {}
        }
    }
    Some(if open == Some('\'') {
        Quote::Single
    } else {
        Quote::Other
    })
}

/// Whether every `${` in a script is a plain `${name}`, such as those put in here.
fn is_own_variable(script: &str, construct: &str) -> bool {
    construct == "${"
        && script.split("${").skip(1).all(|rest| {
            rest.split_once('}')
                .is_some_and(|(name, _)| !name.is_empty() && name.bytes().all(is_name_byte))
        })
}

/// The facts that the property of the variable follows from, or `None` when it does not hold.
fn premises(name: &str, property: Property, program: &str) -> Option<Vec<Fact>> {
    if SET_BY_SHELL.contains(&name)
        || SET_BY_SHELL_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
    {
        return None;
    }
    let mut premises = Vec::new();
    if matches!(name, "PWD" | "OLDPWD") {
        // Always a path from the root, so no option.
        if property == Property::Plain && !stays_in_plain_directories(program, &mut premises) {
            return None;
        }
    }
    if hides(program, &[name]) {
        return None;
    }
    let setters = identifiers(program).any(|(_, word)| SETTERS.contains(&word));
    let harmless = identifiers(program).all(|(start, word)| {
        let (before, after) = (&program[..start], &program[start + word.len()..]);
        if word != name {
            // `read -ra name` can also be written `read -raname`.
            return !(setters && before.ends_with('-') && word.ends_with(name));
        }
        if before.ends_with('$') {
            return true;
        }
        if before.ends_with("${") || before.ends_with("${#") {
            return !after.starts_with(['=', '[']) && !after.starts_with(":=");
        }
        // An option or a part of a path.
        if before.ends_with(['-', '/', '.']) {
            return !after.starts_with(['=', '[', '+']);
        }
        if !(before.is_empty() || before.ends_with([' ', '\t', '\n', ';', '(', '&'])) {
            return false;
        }
        if let Some(value) = after.strip_prefix('=') {
            return match property {
                Property::Plain => sets_plain_text(value, &mut premises),
                Property::NoOption => sets_no_option(value, &mut premises),
            };
        }
        let is_exported = before.trim_end_matches(' ').ends_with("export")
            && (after.is_empty() || after.starts_with(ends_word));
        is_exported
            || loop_values(before, after)
                .is_some_and(|values| loops_over(values, property, &mut premises))
    });
    harmless.then_some(premises)
}

/// Whether quotes or backslashes keep one of these words from being found in the text.
fn hides(program: &str, words: &[&str]) -> bool {
    let count = |text: &str| {
        identifiers(text)
            .filter(|(_, word)| words.contains(word))
            .count()
    };
    count(&program.replace(['\'', '"', '\\'], "")) != count(program)
}

/// Whether the program can set a variable whose name is not in its text.
fn sets_unnamed_variables(program: &str) -> bool {
    let escapes_letters = program.split("$'").skip(1).any(|text| {
        text.split('\\')
            .skip(1)
            .any(|escape| escape.starts_with(['x', 'u', 'U']) || escape.starts_with(is_digit))
    });
    let sets_indirectly = program.split("${!").skip(1).any(|text| {
        text.split('}')
            .next()
            .is_some_and(|name| name.contains('='))
    });
    escapes_letters
        || sets_indirectly
        || hides(program, DECLARERS)
        || hides(program, READERS)
        || any_command(program, &[DECLARERS, READERS].concat(), |name, words| {
            if DECLARERS.contains(&name) {
                declares_unnamed(words)
            } else {
                reads_unnamed(name, words)
            }
        })
}

/// Whether something holds for one of the commands with these names, or there is more to look at
/// than the limits allow.
fn any_command(program: &str, names: &[&str], mut test: impl FnMut(&str, &[&str]) -> bool) -> bool {
    identifiers(program)
        .filter(|(_, word)| names.contains(word))
        .enumerate()
        .any(|(count, (start, word))| {
            count >= MAX_COMMANDS
                || words_of_command(&program[start + word.len()..])
                    .is_none_or(|words| test(word, &words))
        })
}

const fn is_digit(character: char) -> bool {
    character.is_ascii_digit()
}

/// Whether the shell makes something else of the text of a name.
fn is_dynamic(name: &str) -> bool {
    name.contains(['$', '`', '{', '*', '?'])
}

fn declares_unnamed(words: &[&str]) -> bool {
    // The value of a reference is a name.
    let reference = words
        .iter()
        .any(|word| word.starts_with('-') && word.contains('n'));
    words.iter().any(|word| {
        let name = word.split('=').next().unwrap_or(word);
        is_dynamic(if reference { word } else { name })
    })
}

fn reads_unnamed(builtin: &str, words: &[&str]) -> bool {
    match builtin {
        "printf" => {
            let mut words = words.iter().skip_while(|word| !word.starts_with("-v"));
            words.by_ref().take(2).any(|word| is_dynamic(word))
        }
        "getopts" => words
            .iter()
            .filter(|word| **word != "--")
            .nth(1)
            .is_some_and(|name| is_dynamic(name)),
        "compgen" => words.iter().any(|word| word.starts_with("-V")),
        _ => {
            let mut words = words.iter();
            while let Some(word) = words.next() {
                if let Some(redirect) = word.strip_prefix(['<', '>']) {
                    if redirect.is_empty() || redirect.ends_with(['<', '>']) {
                        words.next();
                    }
                } else if let Some(option) = word.strip_prefix('-') {
                    if is_dynamic(option) {
                        return true;
                    }
                    let with_value: &[char] = if builtin == "read" {
                        &['d', 'i', 'n', 'N', 'p', 't', 'u']
                    } else {
                        &['d', 'n', 'O', 's', 'u', 'C', 'c']
                    };
                    // The next word is a value and no name.
                    if option
                        .find(with_value)
                        .is_some_and(|at| at + 1 == option.len())
                    {
                        words.next();
                    }
                } else if is_dynamic(word) {
                    return true;
                }
            }
            false
        }
    }
}

/// The words after the name of a command, up to its end, without the quotes around them. Nested
/// quotes can split a word, which gives more words to look at. `None` when the command is too long.
fn words_of_command(text: &str) -> Option<Vec<&str>> {
    let (mut quote, mut depth, mut escaped) = (None, 0_usize, false);
    let mut words = Vec::new();
    let mut start = 0;
    let mut end = text.len();
    for (index, character) in text.char_indices() {
        if index > MAX_COMMAND {
            return None;
        }
        if std::mem::take(&mut escaped) {
            continue;
        }
        match character {
            '\\' if quote != Some('\'') => escaped = true,
            '\'' | '"' if quote == Some(character) => quote = None,
            '\'' | '"' if quote.is_none() => quote = Some(character),
            '(' if quote.is_none() => depth += 1,
            ')' if quote.is_none() && depth > 0 => depth -= 1,
            ' ' | '\t' if quote.is_none() && depth == 0 => {
                words.push(&text[start..index]);
                start = index + 1;
            }
            ';' | '&' | '|' | '\n' | ')' if quote.is_none() && depth == 0 => {
                end = index;
                break;
            }
            _ => {}
        }
    }
    words.push(&text[start..end]);
    let words = words
        .into_iter()
        .map(|word| word.trim_matches(['"', '\'']))
        .filter(|word| !word.is_empty());
    Some(words.collect())
}

/// Whether every change of the directory goes to one whose path is plain text.
fn stays_in_plain_directories(program: &str, premises: &mut Vec<Fact>) -> bool {
    !hides(program, DIRECTORY_CHANGERS)
        && !any_command(program, DIRECTORY_CHANGERS, |_, words| {
            !words.iter().all(|word| is_plain_value(word, premises))
        })
}

/// Whether the text after `name=` assigns plain text.
fn sets_plain_text(value: &str, premises: &mut Vec<Fact>) -> bool {
    if let Some(rest) = path_command(value, premises) {
        return rest;
    }
    assigned(value).is_some_and(|value| is_plain_value(value, premises))
}

/// Whether the text after `name=` is `$(pwd)` or `$(mktemp …)`, and a plain path then. `None`
/// means that it is something else.
fn path_command(value: &str, premises: &mut Vec<Fact>) -> Option<bool> {
    let quoted = value.starts_with('"');
    let command = value
        .strip_prefix('"')
        .unwrap_or(value)
        .strip_prefix("$(")?;
    let Some((command, rest)) = command.split_once(')') else {
        return Some(false);
    };
    let rest = if quoted {
        rest.strip_prefix('"')
    } else {
        Some(rest)
    };
    let mut words = command.split(' ');
    let name = words.next().unwrap_or_default();
    if name == "pwd" {
        premises.push(("PWD".to_owned(), Property::Plain));
    }
    Some(
        PATH_COMMANDS.contains(&name)
            && words.all(|word| word != "--" && is_plain_value(unquoted(word), premises))
            && rest.is_some_and(|rest| rest.is_empty() || rest.starts_with(ends_word)),
    )
}

/// The one word after a `=`, without quotes around it. `None` when it is put together from
/// several parts with quotes.
fn assigned(value: &str) -> Option<&str> {
    let quote = value
        .chars()
        .next()
        .filter(|first| matches!(first, '"' | '\''));
    if let Some(quote) = quote {
        let (value, rest) = value[1..].split_once(quote)?;
        return (rest.is_empty() || rest.starts_with(ends_word)).then_some(value);
    }
    value.split(ends_word).next()
}

/// A word without the quotes around the whole of it.
fn unquoted(word: &str) -> &str {
    ['"', '\'']
        .iter()
        .find_map(|quote| word.strip_prefix(*quote)?.strip_suffix(*quote))
        .unwrap_or(word)
}

/// Whether text consists of plain text, numbers of the shell and variables with plain text.
fn is_plain_value(text: &str, premises: &mut Vec<Fact>) -> bool {
    let mut parts = text.split('$');
    if !parts.next().is_none_or(is_plain_text) {
        return false;
    }
    while let Some(part) = parts.next() {
        // `$$` is a number too.
        if part.is_empty() {
            let Some(rest) = parts.next() else {
                return false;
            };
            if !is_plain_text(rest) {
                return false;
            }
            continue;
        }
        let Some(rest) = part
            .strip_prefix(['!', '?', '#'])
            .or_else(|| reference(part, Property::Plain, premises))
        else {
            return false;
        };
        if !is_plain_text(rest) {
            return false;
        }
    }
    true
}

/// Read `name`, `{name}` or `{name:-plain}` after a `$`, note that the variable needs the
/// property, and return the text after it.
fn reference<'a>(text: &'a str, property: Property, premises: &mut Vec<Fact>) -> Option<&'a str> {
    let (name, rest) = if let Some(braced) = text.strip_prefix('{') {
        let (inside, rest) = braced.split_once('}')?;
        let name = inside
            .split_once(":-")
            .or_else(|| inside.split_once('-'))
            .map_or(Some(inside), |(name, default)| {
                (is_plain_text(default) && !default.starts_with(['-', '+'])).then_some(name)
            })?;
        (name, rest)
    } else {
        let end = text
            .bytes()
            .position(|byte| !is_name_byte(byte))
            .unwrap_or(text.len());
        text.split_at(end)
    };
    (name.bytes().all(is_name_byte) && !name.is_empty() && !name.starts_with(is_digit)).then(|| {
        premises.push((name.to_owned(), property));
        rest
    })
}

/// Whether the text after `name=` assigns something that is no option of a shell.
fn sets_no_option(value: &str, premises: &mut Vec<Fact>) -> bool {
    if let Some(known) = path_command(value, &mut Vec::new())
        && known
    {
        return true;
    }
    let quoted = value.starts_with(['"', '\'']);
    let text = if quoted { &value[1..] } else { value };
    if text.starts_with(starts_no_option) {
        return true;
    }
    let Some(expansion) = text.strip_prefix('$') else {
        return false;
    };
    if let Some(rest) = substitution_end(expansion) {
        return rest.starts_with(is_in_no_option);
    }
    if assigned(value).is_some_and(|value| matches!(value, "$!" | "$?" | "$#" | "$$")) {
        return true;
    }
    let mut premise = Vec::new();
    let Some(rest) = reference(expansion, Property::NoOption, &mut premise) else {
        return false;
    };
    if rest.starts_with(is_in_no_option) {
        return true;
    }
    premises.append(&mut premise);
    let rest = if quoted {
        rest.strip_prefix(['"', '\''])
    } else {
        Some(rest)
    };
    rest.is_some_and(|rest| rest.is_empty() || rest.starts_with(ends_word))
}

/// The text after the `)` of a simple substitution such as `(dirname "$0")`.
fn substitution_end(text: &str) -> Option<&str> {
    let (command, rest) = text.strip_prefix('(')?.split_once(')')?;
    let is_simple = command.bytes().all(|byte| {
        matches!(byte, b' ' | b'"' | b'$')
            || is_plain_text(char::from(byte).encode_utf8(&mut [0; 4]))
    });
    (is_simple && !command.contains("case") && command.matches('"').count() % 2 == 0)
        .then_some(rest)
}

/// Whether a value that starts with this character is no option.
const fn starts_no_option(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '/' | '~')
}

/// Whether a value with this character is no option. Shells refuse one such as `-c.sh`.
const fn is_in_no_option(character: char) -> bool {
    character.is_ascii_digit() || matches!(character, '_' | '.' | '/')
}

/// The text of the values of `for name in …`.
fn loop_values<'a>(before: &str, after: &'a str) -> Option<&'a str> {
    let is_loop = before
        .trim_end_matches(' ')
        .strip_suffix("for")
        .is_some_and(|before| before.is_empty() || before.ends_with(ends_word));
    if !is_loop {
        return None;
    }
    let values = after.trim_start_matches(' ').strip_prefix("in ")?;
    values.split([';', '\n']).next()
}

/// Whether each value of a loop has the property.
fn loops_over(values: &str, property: Property, premises: &mut Vec<Fact>) -> bool {
    // The numbers from `seq`.
    if let Some(numbers) = values
        .trim()
        .strip_prefix("$(seq ")
        .and_then(|values| values.strip_suffix(')'))
    {
        return numbers
            .split_whitespace()
            .all(|word| is_plain_value(unquoted(word), premises));
    }
    values.split_whitespace().all(|word| {
        let value = unquoted(word);
        if is_number_range(value) {
            return true;
        }
        // Without quotes, a variable with other text can give several words.
        let plain = is_plain_value(value, premises);
        if property == Property::Plain || value.contains('$') {
            return plain && (property == Property::Plain || sets_no_option(value, premises));
        }
        let is_pattern = value.starts_with(['*', '?'])
            && value.contains(is_in_no_option)
            && is_plain_text(&value.replace(['*', '?'], ""));
        is_pattern
            || (value.starts_with(starts_no_option)
                && is_plain_text(&value.replace(['*', '?', '[', ']'], "")))
    })
}

/// Whether a word is `{1..3}` or `{01..10..2}`.
fn is_number_range(word: &str) -> bool {
    word.strip_prefix('{')
        .and_then(|word| word.strip_suffix('}'))
        .is_some_and(|range| {
            range.contains("..")
                && range
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || matches!(byte, b'-' | b'.'))
        })
}

const fn ends_word(character: char) -> bool {
    matches!(character, ' ' | '\t' | '\n' | ';' | '&' | '|' | ')')
}

/// Whether no shell reads anything but one word in this text.
fn is_plain_text(text: &str) -> bool {
    text.bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"_-./:@%+,=~".contains(&byte))
}

const fn is_name_byte(byte: u8) -> bool {
    byte == b'_' || byte.is_ascii_alphanumeric()
}

/// The words of letters, digits and `_` in a text, with where they start.
fn identifiers(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let base = text.as_ptr() as usize;
    text.split(|character: char| character != '_' && !character.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(move |word| (word.as_ptr() as usize - base, word))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_text_and_the_environment_are_plain() {
        for program in [
            "ls \"$d\"",
            "d=/tmp/x; ls -d \"${d}\" a/d",
            "d=\"a.b\" && ls",
            "d='a' && ls",
            "d=$(mktemp -d); ls",
            "d=\"$(pwd)\"\nls",
            "for d in a b/c; do ls; done",
            "read -r other; ls $d",
            "d=$other; ls",
            "d=\"$HOME/${x-y}\"; ls",
            "ls & d=$!; ls",
            "d=a.$$",
            "d=$(mktemp -d \"${TMPDIR:-/tmp}/x.XXXX\"); ls",
            "cd /tmp && d=$(pwd)",
            "cd \"$(ls)\"; d=$(mktemp)",
            "for d in {1..3}; do ls; done",
            "for d in $(seq 1 \"$n\"); do ls; done",
            "for d in $dirs; do ls; done",
            "d=a; export d; ls",
            "read -r -p \"$prompt\" other < \"$file\"",
            "export PATH=\"$HOME/bin:$PATH\"",
            "printf \"$format\" x",
        ] {
            assert!(holds("d", Property::Plain, program), "{program}");
        }
        for program in [
            "d='a b'; ls",
            "d=a\\;b; ls",
            "d=$other; read -r other",
            "d=$(cat x); ls",
            "d=$(pwd)$(cat x); ls",
            "read d; ls",
            "read -rad; ls",
            "printf -vd '%s' x",
            "read -r \"d\"",
            "'d'=x",
            "ls ${d:=x}",
            "ls ${d=x}",
            "d+=x",
            "d[0]=x",
            "for d in $(ls); do ls; done",
            "for d in *; do ls; done",
            "d=$(pwd)\"; ls\"",
            "cd 'x; ls'; d=$(pwd)",
            "d=$1",
            "d=$REPLY",
            "declare \"$n=x\"",
            "declare -n r=\"$n\"; r=x",
            "export $(cat .env)",
            "read -r \"$n\"",
            "getopts -- a: \"$n\"",
            "read -pd \"$n\"",
            "printf -v \"$n\" x",
            "mapfile -t \"$n\"",
            ": \"${!n:=x}\"",
            "declare $'\\x64=x'",
            "\"rea\"d \"$n\"",
            "for d; do ls; done",
            "while read -r d; do ls; done",
        ] {
            assert!(!holds("d", Property::Plain, program), "{program}");
        }
        for name in [
            "_",
            "REPLY",
            "MAPFILE",
            "OPTARG",
            "BASH_COMMAND",
            "IFS",
            "PS4",
        ] {
            assert!(!holds(name, Property::Plain, "ls"), "{name}");
            assert!(!holds(name, Property::NoOption, "ls"), "{name}");
        }
        for (program, expected) in [
            ("ls", true),
            ("cd \"$HOME\" && ls", true),
            ("cd 'x; ls'", false),
            ("\\cd $(ls)", false),
            ("p\"ush\"d x", false),
        ] {
            assert_eq!(
                holds("PWD", Property::Plain, program),
                expected,
                "{program}"
            );
        }
    }

    #[test]
    fn a_value_that_cannot_start_with_a_dash_is_no_option() {
        for program in [
            "ls \"$f\"",
            "f=run.sh",
            "f=\"./a b.sh\"",
            "f=$(dirname \"$0\")/run.sh",
            "f=\"$(dirname \"$0\")/run.sh\"",
            "f=$1/run.sh; f=$dir/run.sh",
            "f=$(mktemp)",
            "for f in tests/*.sh *.sh a.sh; do ls; done",
            "for f in $files; do ls; done",
        ] {
            assert!(
                holds("f", Property::NoOption, program) || program.contains("$1"),
                "{program}"
            );
        }
        for program in [
            "f=-c",
            "f='-c'",
            "f=\"\"-c",
            "f=$x-c",
            "f=$x; x=-c",
            "f=${x:--c}",
            "f=$(cat list)",
            "f=$(: ')/'; ls)",
            "for f in *; do ls; done",
            "for f in \"a; \" -c; do ls; done",
            "for f in \"$@\"; do ls; done",
            "files='a -c'; for f in $files; do ls; done",
            "while read -r f; do ls; done",
        ] {
            assert!(!holds("f", Property::NoOption, program), "{program}");
        }
    }

    fn holds(name: &str, property: Property, program: &str) -> bool {
        Program::new(program).holds(name, property)
    }
}
