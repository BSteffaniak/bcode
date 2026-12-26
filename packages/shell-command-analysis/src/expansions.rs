//! Visits the commands inside the words that a shell expands.

use super::{Adapter, WalkContext, argument_shape, error, nested_shell};
use bcode_shell_command_analysis_models::{
    ShellAnalysis, ShellAnalysisError, ShellAnalysisErrorKind, ShellAnalysisLimitKind,
    ShellAnalysisRequest, ShellCommandId, ShellCommandRelation, ShellIncompleteReason,
};
use brush_parser::ast;
use brush_parser::word::{self, WordPiece, WordPieceWithSource};
use brush_parser::{Parser, tokenize_str};
use std::io::Cursor;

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
        if argument_shape::unsupported(&pieces) {
            return Err(self.parser_error("unsupported nested parameter or arithmetic expansion"));
        }
        let mut operands = Vec::new();
        argument_shape::operands(&pieces, quoted, &mut operands);
        for operand in operands {
            if depth >= self.request.limits.max_nesting_depth {
                return Err(self.parser_error("nested parameter expansion analysis limit exceeded"));
            }
            if operand.quoted && argument_shape::uncertain_end(&self.pieces(operand.text, true)?) {
                self.mark_unsupported("quote_in_parameter_operand", None);
            }
            self.expansions(
                operand.text,
                operand.quoted,
                parent_id,
                context,
                depth.saturating_add(1),
            )?;
        }
        let mut scripts = Vec::new();
        collect_substitutions(&pieces, quoted, &mut scripts);
        for script in scripts {
            if ends_in_comment(&script) {
                self.mark_unsupported("comment_in_command_substitution", None);
            }
            self.script(
                script.source,
                ShellCommandRelation::CommandSubstitution,
                parent_id,
                context,
                depth,
            )?;
        }
        Ok(())
    }

    fn pieces(
        &self,
        text: &str,
        quoted: bool,
    ) -> Result<Vec<WordPieceWithSource>, ShellAnalysisError> {
        if quoted {
            word::parse_heredoc(text, &self.options)
        } else {
            word::parse(text, &self.options)
        }
        .map_err(|word_error| self.parser_error(&word_error.to_string()))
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
            self.subscript(subscript, parent_id, context, depth)?;
        }
        match &assignment.value {
            ast::AssignmentValue::Scalar(word) => {
                self.expansions(&word.value, false, parent_id, context, depth)
            }
            ast::AssignmentValue::Array(elements) => {
                for (subscript, value) in elements {
                    if let Some(subscript) = subscript {
                        self.subscript(&subscript.value, parent_id, context, depth)?;
                    }
                    self.expansions(&value.value, false, parent_id, context, depth)?;
                }
                Ok(())
            }
        }
    }

    /// Visit an array subscript. The shell evaluates it as arithmetic, which reads the values of
    /// the names in it as arithmetic too, so only a plain number is fully known.
    fn subscript(
        &mut self,
        subscript: &str,
        parent_id: Option<ShellCommandId>,
        context: WalkContext,
        depth: u16,
    ) -> Result<(), ShellAnalysisError> {
        if !subscript.is_empty() && subscript.bytes().all(|byte| byte.is_ascii_digit()) {
            return Ok(());
        }
        self.mark_unsupported("array_subscript", None);
        self.expansions(subscript, false, parent_id, context, depth)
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
            // A quoted delimiter keeps the body as it is written, a descriptor is no word, and a
            // process substitution is marked unsupported where it is converted.
            ast::IoRedirect::HereDocument(_, _)
            | ast::IoRedirect::File(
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

    /// Extract the commands of a fixed script that `command` gives to a shell with `-c`.
    pub(super) fn nested_shell(
        &mut self,
        command: &ast::SimpleCommand,
        executable: &ast::Word,
        id: ShellCommandId,
        context: WalkContext,
        depth: u16,
    ) -> Result<(), ShellAnalysisError> {
        let nested_shell::Argument::Literal(name) = self.argument(executable)? else {
            return Ok(());
        };
        let mut arguments = Vec::new();
        for item in command.suffix.iter().flat_map(|suffix| &suffix.0) {
            // After the executable, a word that reads like an assignment is an argument.
            if let ast::CommandPrefixOrSuffixItem::Word(word)
            | ast::CommandPrefixOrSuffixItem::AssignmentWord(_, word) = item
            {
                arguments.push(self.argument(word)?);
            }
        }
        match nested_shell::script(&name, &arguments) {
            nested_shell::Script::None => {}
            nested_shell::Script::Fixed(source) => {
                let relation = ShellCommandRelation::NestedShell;
                // The nested shell can know syntax that this dialect does not.
                if self
                    .script(source, relation, Some(id), context, depth)
                    .is_err()
                {
                    self.mark_unsupported("nested_shell_script", executable.loc.as_ref());
                }
            }
            nested_shell::Script::Unknown => {
                let span = executable
                    .loc
                    .as_ref()
                    .map(|span| self.owned_span(span))
                    .transpose()?
                    .unwrap_or_default();
                self.incomplete
                    .push(ShellIncompleteReason::DynamicShellSource { span });
            }
        }
        Ok(())
    }

    fn argument(&self, word: &ast::Word) -> Result<nested_shell::Argument, ShellAnalysisError> {
        let pieces = self.pieces(&word.value, false)?;
        Ok(nested_shell::literal(&pieces, false).map_or_else(
            || nested_shell::Argument::Unknown(argument_shape::shape(&pieces)),
            nested_shell::Argument::Literal,
        ))
    }

    /// Whether a word contains `$'…'`, whose escapes are not decoded into its static value.
    pub(super) fn is_ansi_c_quoted(&self, word: &ast::Word) -> bool {
        self.pieces(&word.value, false).is_ok_and(|pieces| {
            pieces
                .iter()
                .any(|piece| matches!(piece.piece, WordPiece::AnsiCQuotedText(_)))
        })
    }

    /// Analyze the source of a substitution or of a nested shell, and add what it contains.
    fn script(
        &mut self,
        source: String,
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
        let program = Parser::new(Cursor::new(source.as_bytes()), &self.options)
            .parse_program()
            .map_err(|parse_error| {
                error(
                    self.request.dialect,
                    ShellAnalysisErrorKind::Syntax,
                    format!("invalid command substitution: {parse_error}"),
                )
            })?;
        let request = ShellAnalysisRequest {
            schema_version: self.request.schema_version,
            source,
            dialect: self.request.dialect,
            limits: self.request.limits,
        };
        let mut adapter = Adapter::new(&request, self.options.clone());
        let context = WalkContext {
            relation,
            parent_id,
            substitution_depth: context
                .substitution_depth
                .saturating_add(u16::from(relation != ShellCommandRelation::NestedShell)),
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
