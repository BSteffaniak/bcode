//! Visits the commands inside the words that a shell expands.

use super::{
    Adapter, WalkContext, argument_shape, error, literal, nested_shell, parse, word_pieces,
};
use argument_shape::Part;
use bcode_shell_command_analysis_models::{
    ShellAnalysis, ShellAnalysisError, ShellAnalysisErrorKind, ShellAnalysisLimitKind,
    ShellAnalysisRequest, ShellArgumentShape, ShellCommandId, ShellCommandRelation,
    ShellIncompleteReason, ShellWord,
};
use brush_parser::ast;
use brush_parser::word::{WordPiece, WordPieceWithSource};
use brush_parser::{ParserOptions, tokenize_str};

/// Builtins that evaluate an argument, or a value that they read, as arithmetic.
const EVALUATING_BUILTINS: &[&str] = &[
    "let",
    "declare",
    "typeset",
    "local",
    "readonly",
    "export",
    "read",
    "mapfile",
    "readarray",
];

/// Commands that evaluate the subscript of the name after `-v`.
const NAMING_BUILTINS: &[&str] = &["printf", "test", "["];

/// Variables whose value a shell expands when it uses them.
const EXPANDED_VARIABLES: &[&str] = &["PS4", "BASH_ENV", "ENV"];

/// Commands that set the variables that their arguments name before a `=`.
const DECLARING_COMMANDS: &[&str] = &[
    "declare",
    "typeset",
    "local",
    "readonly",
    "export",
    "env",
    "/usr/bin/env",
    "/bin/env",
];

/// Builtins that set the variables that their arguments name.
const READING_BUILTINS: &[&str] = &["printf", "read", "mapfile", "readarray", "getopts"];

impl Adapter<'_> {
    /// Visit the text of one word. With `quoted`, the text is inside double quotes or a
    /// here-document, where `'` and `"` do not keep the shell from expanding.
    pub(super) fn expansions(
        &mut self,
        text: &str,
        quoted: bool,
        parent_id: Option<ShellCommandId>,
        context: WalkContext,
        depth: u16,
    ) -> Result<(), ShellAnalysisError> {
        let pieces = self.pieces(text, quoted)?;
        self.literal_text(&literal::rendered(&pieces));
        if argument_shape::unrecognized_expansion(&pieces) {
            self.mark_unsupported("expansion", None);
        }
        if self.options.sh_mode && argument_shape::has_dollar_quotes(&pieces) {
            self.mark_unsupported("dollar_quotes", None);
        }
        let mut parts = Vec::new();
        if let Err(construct) = argument_shape::parts(&pieces, quoted, &mut parts) {
            self.mark_unsupported(construct, None);
        }
        for part in parts {
            if depth >= self.request.limits.max_nesting_depth {
                return Err(self.parser_error("nested parameter expansion analysis limit exceeded"));
            }
            let depth = depth.saturating_add(1);
            match part {
                Part::Operand(operand) => {
                    if operand.quoted
                        && argument_shape::uncertain_end(&self.pieces(operand.text, true)?)
                    {
                        self.mark_unsupported("quote_in_parameter_operand", None);
                    }
                    self.expansions(operand.text, operand.quoted, parent_id, context, depth)?;
                }
                Part::Arithmetic(expression) => {
                    self.arithmetic(expression, parent_id, context, depth)?;
                }
                Part::Indirect => self.evaluates_values = true,
            }
        }
        let mut scripts = Vec::new();
        collect_substitutions(&pieces, quoted, &mut scripts);
        for script in scripts {
            if ends_in_comment(&script) {
                self.mark_unsupported("comment_in_command_substitution", None);
            }
            self.script(
                script.source,
                self.options.clone(),
                ShellCommandRelation::CommandSubstitution,
                parent_id,
                context,
                depth,
            )?;
        }
        Ok(())
    }

    /// Visit an arithmetic expression. The shell also evaluates the values of the variables in
    /// it, so a value with a substitution in a subscript runs that substitution.
    pub(super) fn arithmetic(
        &mut self,
        expression: &str,
        parent_id: Option<ShellCommandId>,
        context: WalkContext,
        depth: u16,
    ) -> Result<(), ShellAnalysisError> {
        if expression.bytes().all(|byte| byte.is_ascii_digit()) {
            return Ok(());
        }
        self.evaluates_values = true;
        if !argument_shape::is_arithmetic(&self.pieces(expression, true)?) {
            self.mark_unsupported("arithmetic", None);
        }
        self.expansions(expression, true, parent_id, context, depth)
    }

    /// Note text that reaches a variable or a program as it is written.
    fn literal_text(&mut self, text: &str) {
        self.evaluable_text.add(text);
    }

    /// Note whether a simple command evaluates arguments or values as arithmetic.
    pub(super) fn builtin(&mut self, words: &[&str]) {
        self.evaluates_values |= words.iter().any(|word| EVALUATING_BUILTINS.contains(word))
            || (words.iter().any(|word| NAMING_BUILTINS.contains(word))
                && words.iter().any(|word| word.starts_with("-v")));
        // The environment hands functions to Bash in this form.
        if words.iter().any(|word| word.contains("=() {")) {
            self.mark_unsupported("exported_function", None);
        }
        let sets_expanded_variable = (words.iter().any(|word| DECLARING_COMMANDS.contains(word))
            && words.iter().any(|word| {
                word.split_once('=').is_some_and(|(name, value)| {
                    EXPANDED_VARIABLES.contains(&name.strip_suffix('+').unwrap_or(name))
                        && literal::has_substitution(value)
                })
            }))
            || (words.iter().any(|word| READING_BUILTINS.contains(word))
                && words.iter().any(|word| {
                    EXPANDED_VARIABLES.contains(&word.strip_prefix("-v").unwrap_or(word))
                }));
        if sets_expanded_variable {
            self.mark_unsupported("substitution_in_expanded_variable", None);
        }
    }

    /// Visit the operands of `[[ … ]]`.
    pub(super) fn extended_test(
        &mut self,
        test: &ast::ExtendedTestExpr,
        context: WalkContext,
        depth: u16,
    ) -> Result<(), ShellAnalysisError> {
        if depth > self.request.limits.max_nesting_depth {
            return Err(self.parser_error("nested test analysis limit exceeded"));
        }
        let deeper = depth.saturating_add(1);
        match test {
            ast::ExtendedTestExpr::And(left, right) | ast::ExtendedTestExpr::Or(left, right) => {
                self.extended_test(left, context, deeper)?;
                self.extended_test(right, context, deeper)
            }
            ast::ExtendedTestExpr::Not(test) | ast::ExtendedTestExpr::Parenthesized(test) => {
                self.extended_test(test, context, deeper)
            }
            ast::ExtendedTestExpr::UnaryTest(predicate, word) => {
                self.evaluates_values |= matches!(
                    predicate,
                    ast::UnaryPredicate::ShellVariableIsSetAndAssigned
                        | ast::UnaryPredicate::ShellVariableIsSetAndNameRef
                );
                self.expansions(&word.value, false, None, context, depth)
            }
            ast::ExtendedTestExpr::BinaryTest(predicate, left, right) => {
                self.evaluates_values |= matches!(
                    predicate,
                    ast::BinaryPredicate::ArithmeticEqualTo
                        | ast::BinaryPredicate::ArithmeticNotEqualTo
                        | ast::BinaryPredicate::ArithmeticLessThan
                        | ast::BinaryPredicate::ArithmeticLessThanOrEqualTo
                        | ast::BinaryPredicate::ArithmeticGreaterThan
                        | ast::BinaryPredicate::ArithmeticGreaterThanOrEqualTo
                );
                self.expansions(&left.value, false, None, context, depth)?;
                self.expansions(&right.value, false, None, context, depth)
            }
        }
    }

    pub(super) fn pieces(
        &self,
        text: &str,
        quoted: bool,
    ) -> Result<Vec<WordPieceWithSource>, ShellAnalysisError> {
        word_pieces::parse(text, quoted, &self.options)
            .map_err(|message| self.parser_error(&message))
    }

    fn parser_error(&self, message: &str) -> ShellAnalysisError {
        error(
            self.request.dialect,
            ShellAnalysisErrorKind::Parser,
            message.to_owned(),
        )
    }

    /// Visit the subscript and the value of an assignment.
    pub(super) fn assignment_expansions(
        &mut self,
        assignment: &ast::Assignment,
        parent_id: Option<ShellCommandId>,
        context: WalkContext,
        depth: u16,
    ) -> Result<(), ShellAnalysisError> {
        if let ast::AssignmentName::ArrayElementName(_, subscript) = &assignment.name {
            self.arithmetic(subscript, parent_id, context, depth)?;
        }
        if matches!(
            &assignment.name,
            ast::AssignmentName::ArrayElementName(name, _) | ast::AssignmentName::VariableName(name)
                if name == "BASH_ALIASES"
        ) {
            self.mark_unsupported("alias_definition", None);
        }
        match &assignment.value {
            ast::AssignmentValue::Scalar(word) => {
                if let ast::AssignmentName::VariableName(name) = &assignment.name
                    && EXPANDED_VARIABLES.contains(&name.as_str())
                {
                    let pieces = self.pieces(&word.value, false)?;
                    // Many programs use `ENV` for something else, and only an interactive shell
                    // expands it, so its value may be unknown.
                    if literal::has_substitution(&literal::rendered(&pieces))
                        || (name != "ENV" && self.outer.script(&pieces, true).is_none())
                    {
                        self.mark_unsupported("substitution_in_expanded_variable", None);
                    }
                }
                self.expansions(&word.value, false, parent_id, context, depth)
            }
            ast::AssignmentValue::Array(elements) => {
                for (subscript, value) in elements {
                    if let Some(subscript) = subscript {
                        self.arithmetic(&subscript.value, parent_id, context, depth)?;
                    }
                    self.expansions(&value.value, false, parent_id, context, depth)?;
                }
                Ok(())
            }
        }
    }

    /// Visit the target of a redirection, or the body of a here-document.
    pub(super) fn redirection_expansions(
        &mut self,
        redirect: &ast::IoRedirect,
        parent_id: Option<ShellCommandId>,
        context: WalkContext,
        depth: u16,
    ) -> Result<(), ShellAnalysisError> {
        match redirect {
            ast::IoRedirect::File(
                _,
                _,
                ast::IoFileRedirectTarget::Filename(word)
                | ast::IoFileRedirectTarget::Duplicate(word),
            )
            | ast::IoRedirect::HereString(_, word)
            | ast::IoRedirect::OutputAndError(word, _) => {
                self.expansions(&word.value, false, parent_id, context, depth)
            }
            ast::IoRedirect::HereDocument(_, document) if document.requires_expansion => {
                self.here_document(document, parent_id, context, depth)
            }
            // A quoted delimiter keeps the body as it is written.
            ast::IoRedirect::HereDocument(_, document) => {
                self.literal_text(&document.doc.value);
                Ok(())
            }
            // A descriptor is no word, and a process substitution is visited where it is
            // converted.
            ast::IoRedirect::File(
                _,
                _,
                ast::IoFileRedirectTarget::Fd(_)
                | ast::IoFileRedirectTarget::ProcessSubstitution(_, _),
            ) => Ok(()),
        }
    }

    fn here_document(
        &mut self,
        document: &ast::IoHereDocument,
        parent_id: Option<ShellCommandId>,
        context: WalkContext,
        depth: u16,
    ) -> Result<(), ShellAnalysisError> {
        // The shell joins lines at a backslash before it looks for the delimiter; the parser does
        // not, so the two can disagree on where the body ends.
        let (body, joins_next_line) = join_lines(&document.doc.value);
        let delimiter = document.here_end.value.trim();
        let ends_early = body.len() != document.doc.value.len()
            && body.lines().any(|line| {
                let line = if document.remove_tabs {
                    line.trim_start_matches('\t')
                } else {
                    line
                };
                line == delimiter
            });
        if joins_next_line || ends_early {
            self.mark_unsupported("line_continuation_in_here_document", None);
        }
        self.expansions(&body, true, parent_id, context, depth)
    }

    /// Extract the commands of the scripts that `command` hands to a shell: after `-c`, on the
    /// standard input, or to a builtin such as `trap`.
    pub(super) fn nested_shell(
        &mut self,
        command: &ast::SimpleCommand,
        executable: &ast::Word,
        id: ShellCommandId,
        context: WalkContext,
        depth: u16,
    ) -> Result<(), ShellAnalysisError> {
        let Some(name) = literal::value(&self.pieces(&executable.value, false)?, false) else {
            return Ok(());
        };
        if !nested_shell::is_relevant(&name) {
            return Ok(());
        }
        let mut words = Vec::new();
        for item in command.suffix.iter().flat_map(|suffix| &suffix.0) {
            match item {
                // After the executable, a word that reads like an assignment is an argument.
                ast::CommandPrefixOrSuffixItem::Word(word)
                | ast::CommandPrefixOrSuffixItem::AssignmentWord(_, word) => {
                    words.push(Some(self.pieces(&word.value, false)?));
                }
                ast::CommandPrefixOrSuffixItem::ProcessSubstitution(_, _) => words.push(None),
                ast::CommandPrefixOrSuffixItem::IoRedirect(_) => {}
            }
        }
        let arguments = words
            .iter()
            .map(|word| {
                let value = word
                    .as_ref()
                    .and_then(|pieces| literal::value(pieces, false));
                let shape = || match word {
                    // As a file by its path, it is no option of the shell.
                    Some(pieces) if self.outer.is_no_option(pieces) => super::process_path(),
                    Some(pieces) => argument_shape::shape(pieces),
                    None => super::process_path(),
                };
                value.map_or_else(
                    || nested_shell::Argument::Unknown(shape()),
                    nested_shell::Argument::Literal,
                )
            })
            .collect::<Vec<_>>();
        for script in nested_shell::scripts(&name, &arguments) {
            let (source, language) = match script {
                nested_shell::Script::Fixed(source, language) => (Some(source), language),
                nested_shell::Script::Argument(index, language) => {
                    let source = words[index]
                        .as_ref()
                        .and_then(|pieces| self.outer.script(pieces, false));
                    (source, language)
                }
                nested_shell::Script::Unknown => (None, nested_shell::Language::Same),
                nested_shell::Script::Input(language) => {
                    let Some(source) = self.input_script(command)? else {
                        self.shell_input.is_read = true;
                        continue;
                    };
                    (source, language)
                }
            };
            self.shell_script(source, language, executable, id, context, depth)?;
        }
        Ok(())
    }

    /// Tell the words of `env NAME=$value command` apart: the value stays in its word when it is
    /// plain text.
    pub(super) fn env_assignments(
        &self,
        command: &ast::SimpleCommand,
        executable: &ShellWord,
        arguments: &mut [ShellWord],
    ) -> Result<(), ShellAnalysisError> {
        let is_env = |word: &ShellWord| {
            super::static_word_value(word).is_some_and(|name| nested_shell::basename(name) == "env")
        };
        let mut place = if is_env(executable) {
            0
        } else if super::static_word_value(executable).is_some_and(nested_shell::is_launcher)
            && let Some(index) = arguments.iter().position(is_env)
        {
            index + 1
        } else {
            return Ok(());
        };
        let words = command
            .suffix
            .iter()
            .flat_map(|suffix| &suffix.0)
            .filter_map(|item| match item {
                ast::CommandPrefixOrSuffixItem::Word(word)
                | ast::CommandPrefixOrSuffixItem::AssignmentWord(_, word) => Some(Some(word)),
                ast::CommandPrefixOrSuffixItem::ProcessSubstitution(_, _) => Some(None),
                ast::CommandPrefixOrSuffixItem::IoRedirect(_) => None,
            })
            .collect::<Vec<_>>();
        while let Some(argument) = arguments.get_mut(place) {
            match argument {
                ShellWord::Static { value, .. } => {
                    if matches!(value.as_str(), "-u" | "--unset" | "-C" | "--chdir") {
                        place += 1;
                    } else if !value.starts_with('-') && !value.contains('=') {
                        break;
                    }
                }
                ShellWord::Dynamic { shape, .. } => {
                    let Some(Some(word)) = words.get(place) else {
                        break;
                    };
                    let pieces = self.outer.quote_plain(&self.pieces(&word.value, false)?);
                    let one = argument_shape::shape(&pieces);
                    // The name is there, so the word is never empty.
                    if !matches!(&one, ShellArgumentShape::One { prefix, .. } if prefix.contains('='))
                    {
                        break;
                    }
                    *shape = one;
                }
            }
            place += 1;
        }
        Ok(())
    }

    /// The text that a here-document or a here-string gives to a command as its standard input:
    /// `None` without one, and `Some(None)` when the text is not known.
    #[allow(clippy::option_option)]
    fn input_script(
        &self,
        command: &ast::SimpleCommand,
    ) -> Result<Option<Option<String>>, ShellAnalysisError> {
        let items = command
            .prefix
            .iter()
            .flat_map(|prefix| &prefix.0)
            .chain(command.suffix.iter().flat_map(|suffix| &suffix.0));
        let mut input = None;
        for item in items {
            let ast::CommandPrefixOrSuffixItem::IoRedirect(redirect) = item else {
                continue;
            };
            // The last redirection of the standard input counts.
            match redirect {
                ast::IoRedirect::HereDocument(None | Some(0), document) => {
                    input = Some(if document.requires_expansion {
                        let (body, _) = join_lines(&document.doc.value);
                        self.outer.script(&self.pieces(&body, true)?, true)
                    } else {
                        Some(document.doc.value.clone())
                    });
                }
                ast::IoRedirect::HereString(None | Some(0), word) => {
                    let pieces = self.pieces(&word.value, false)?;
                    input = Some(
                        matches!(
                            argument_shape::shape(&pieces),
                            ShellArgumentShape::One { .. }
                        )
                        .then(|| self.outer.script(&pieces, false))
                        .flatten(),
                    );
                }
                ast::IoRedirect::File(
                    None | Some(0),
                    ast::IoFileRedirectKind::Read
                    | ast::IoFileRedirectKind::ReadAndWrite
                    | ast::IoFileRedirectKind::DuplicateInput,
                    _,
                ) => input = None,
                _ => {}
            }
        }
        Ok(input)
    }

    fn shell_script(
        &mut self,
        source: Option<String>,
        language: nested_shell::Language,
        shell: &ast::Word,
        id: ShellCommandId,
        context: WalkContext,
        depth: u16,
    ) -> Result<(), ShellAnalysisError> {
        let span = shell
            .loc
            .as_ref()
            .map(|span| self.owned_span(span))
            .transpose()?
            .unwrap_or_default();
        let options = match language {
            nested_shell::Language::Posix => super::parser_options(true),
            nested_shell::Language::Bash => super::parser_options(false),
            nested_shell::Language::Same => self.options.clone(),
            nested_shell::Language::Other => {
                self.mark_unsupported("nested_shell_language", shell.loc.as_ref());
                return Ok(());
            }
        };
        let Some(source) = source else {
            self.incomplete
                .push(ShellIncompleteReason::DynamicShellSource { span });
            return Ok(());
        };
        let relation = ShellCommandRelation::NestedShell;
        if let Err(error) = self.script(source, options, relation, Some(id), context, depth) {
            self.incomplete
                .push(ShellIncompleteReason::UnsupportedConstruct {
                    construct: format!("nested_shell_script: {}", error.message),
                    span: Some(span),
                });
        }
        Ok(())
    }

    /// Analyze the source of a substitution, a subshell or a nested shell, and add what it contains.
    pub(super) fn script(
        &mut self,
        source: String,
        options: ParserOptions,
        relation: ShellCommandRelation,
        parent_id: Option<ShellCommandId>,
        context: WalkContext,
        depth: u16,
    ) -> Result<(), ShellAnalysisError> {
        if context.substitution_depth >= self.request.limits.max_substitutions {
            self.incomplete.push(ShellIncompleteReason::LimitExceeded {
                limit: ShellAnalysisLimitKind::Substitutions,
                maximum: u32::from(self.request.limits.max_substitutions),
            });
            return Ok(());
        }
        let program = parse(self.request.dialect, &source, &options)?;
        // Read as `sh` does, these are other commands; an `sh` that is Bash evaluates them.
        self.evaluates_values |=
            options.sh_mode && (source.contains("((") || source.contains("[["));
        let request = ShellAnalysisRequest {
            schema_version: self.request.schema_version,
            source,
            dialect: self.request.dialect,
            limits: self.request.limits,
        };
        let mut adapter = Adapter::new(&request, options, self.outer);
        let context = WalkContext {
            relation,
            parent_id,
            substitution_depth: context.substitution_depth.saturating_add(u16::from(
                relation == ShellCommandRelation::CommandSubstitution,
            )),
            ..context
        };
        for list in &program.complete_commands {
            adapter.compound_list(list, context, depth.saturating_add(1))?;
        }
        let ShellAnalysis {
            commands,
            redirections,
            diagnostics,
            ..
        } = {
            self.incomplete.append(&mut adapter.incomplete);
            self.evaluates_values |= adapter.evaluates_values;
            self.evaluable_text.append(&adapter.evaluable_text);
            self.shell_input.append(&mut adapter.shell_input);
            adapter.finish()
        };
        let before = self.commands.len();
        for mut command in commands {
            command.id =
                ShellCommandId(u32::try_from(before + command.id.0 as usize).unwrap_or(u32::MAX));
            command.parent_id = parent_id;
            self.commands.push(command);
        }
        self.redirections.extend(redirections);
        self.diagnostics.extend(diagnostics);
        Ok(())
    }
}

/// The source of one command substitution, as the shell reads it.
struct Substitution {
    source: String,
    backquoted: bool,
}

fn collect_substitutions(
    pieces: &[WordPieceWithSource],
    quoted: bool,
    substitutions: &mut Vec<Substitution>,
) {
    for piece in pieces {
        match &piece.piece {
            WordPiece::CommandSubstitution(source) => substitutions.push(Substitution {
                source: source.clone(),
                backquoted: false,
            }),
            WordPiece::BackquotedCommandSubstitution(source) => substitutions.push(Substitution {
                source: unescape_backquoted(source, quoted),
                backquoted: true,
            }),
            WordPiece::DoubleQuotedSequence(nested)
            | WordPiece::GettextDoubleQuotedSequence(nested) => {
                collect_substitutions(nested, true, substitutions);
            }
            WordPiece::Text(_)
            | WordPiece::SingleQuotedText(_)
            | WordPiece::AnsiCQuotedText(_)
            | WordPiece::TildeExpansion(_)
            | WordPiece::ParameterExpansion(_)
            | WordPiece::EscapeSequence(_)
            | WordPiece::ArithmeticExpression(_) => {}
        }
    }
}

/// Remove the backslashes that the shell removes before it reads a backquoted script. The parser
/// has already removed those before a backquote.
fn unescape_backquoted(source: &str, quoted: bool) -> String {
    let mut script = String::with_capacity(source.len());
    let mut characters = source.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '\\'
            && let Some(escaped) =
                characters.next_if(|next| matches!(next, '\\' | '$') || (quoted && *next == '"'))
        {
            script.push(escaped);
        } else {
            script.push(character);
        }
    }
    script
}

/// Whether a comment reaches the `)` that ended a substitution. The shell reads that `)` as part
/// of the comment and goes on, so the parser ended the substitution too early.
fn ends_in_comment(script: &Substitution) -> bool {
    let last_line = script.source.lines().next_back().unwrap_or_default();
    if script.backquoted || !last_line.contains('#') {
        return false;
    }
    match (
        tokenize_str(&script.source),
        tokenize_str(&format!("{} word", script.source)),
    ) {
        (Ok(tokens), Ok(extended)) => tokens.len() == extended.len(),
        _ => true,
    }
}

/// Join the lines of an unquoted here-document at each backslash before a newline, and tell
/// whether the last line would join the line after the body.
fn join_lines(body: &str) -> (String, bool) {
    let mut joined = String::with_capacity(body.len());
    let mut open = false;
    let mut characters = body.chars();
    while let Some(character) = characters.next() {
        open = false;
        if character != '\\' {
            joined.push(character);
            continue;
        }
        match characters.next() {
            Some('\n') => open = true,
            Some(escaped) => joined.extend(['\\', escaped]),
            None => joined.push('\\'),
        }
    }
    (joined, open)
}
