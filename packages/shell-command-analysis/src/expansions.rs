//! Visits the commands inside the words that a shell expands.

use super::{
    Adapter, WalkContext, argument_shape, builtins, error, literal, nested_shell, parse,
    word_pieces,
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
    "unset",
    "wait",
    "getopts",
];

/// Commands that evaluate the subscript of the name after `-v`.
const NAMING_BUILTINS: &[&str] = &["printf", "test", "["];

/// What a previous pipeline stage hands to this command on standard input.
#[derive(Clone)]
pub enum PipedInput {
    /// Statically proven script text produced by `echo`, `printf`, or `cat <<EOF`/`<<<`.
    Known(String),
    /// Standard input comes from a pipeline whose output text is not statically known.
    Unknown,
}

enum SuffixEntry<'b> {
    Word(Vec<WordPieceWithSource>, &'b ast::Word),
    ProcessSub(&'b ast::SubshellCommand),
}

struct ResolvedNestedScript<'b> {
    span_word: &'b ast::Word,
    source: Option<String>,
    language: nested_shell::Language,
    file_word: Option<ast::Word>,
    option_position: bool,
    chdir: Option<nested_shell::EnvChdir>,
}

/// How a command's own stdin redirections supply a script to a shell.
enum StdinScript {
    /// No stdin redirection on this command (inherits outer stdin or pipeline).
    Inherited,
    /// Statically known script text (here-doc, here-string, `< /dev/null`, or certain `< <(...)`).
    Known(String),
    /// Redirected from a file whose path may be resolvable by policy (`sh < file.sh`), or from
    /// an unknown dynamic source / unknown process substitution / descriptor.
    Unknown { file_word: Option<ast::Word> },
}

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
        if literal::has_hidden_expansion(&pieces) {
            self.mark_unsupported("undecodable_quotes", None);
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
                Part::Indirect => self.evaluates_values(),
                Part::Default(Some(name), default) => {
                    self.assigned_default(name, default.text, default.quoted)?;
                }
                Part::Default(None, _) => self.unknown_name(""),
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
        // Without a name in it, it sets nothing.
        self.variables.splits |= expression.contains(|character: char| {
            character.is_ascii_alphabetic() || "_$`".contains(character)
        });
        if !argument_shape::is_arithmetic(&self.pieces(expression, true)?) {
            self.mark_unsupported("arithmetic", None);
        }
        self.expansions(expression, true, parent_id, context, depth)
    }

    /// Note that the value of a variable or an argument is evaluated as arithmetic, which can set
    /// `IFS` to a number.
    const fn evaluates_values(&mut self) {
        self.evaluates_values = true;
        self.variables.splits = true;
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
                if matches!(
                    predicate,
                    ast::UnaryPredicate::ShellVariableIsSetAndAssigned
                        | ast::UnaryPredicate::ShellVariableIsSetAndNameRef
                ) {
                    self.evaluates_values();
                }
                self.expansions(&word.value, false, None, context, depth)
            }
            ast::ExtendedTestExpr::BinaryTest(predicate, left, right) => {
                if matches!(
                    predicate,
                    ast::BinaryPredicate::ArithmeticEqualTo
                        | ast::BinaryPredicate::ArithmeticNotEqualTo
                        | ast::BinaryPredicate::ArithmeticLessThan
                        | ast::BinaryPredicate::ArithmeticLessThanOrEqualTo
                        | ast::BinaryPredicate::ArithmeticGreaterThan
                        | ast::BinaryPredicate::ArithmeticGreaterThanOrEqualTo
                ) {
                    self.evaluates_values();
                }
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
        self.assignment_value(assignment)?;
        match &assignment.value {
            ast::AssignmentValue::Scalar(word) => {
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

    fn collect_nested_arguments<'b>(
        &self,
        command: &'b ast::SimpleCommand,
        resolved_arguments: &[ShellWord],
    ) -> Result<(Vec<SuffixEntry<'b>>, Vec<nested_shell::Argument>), ShellAnalysisError> {
        let mut entries = Vec::new();
        for item in command.suffix.iter().flat_map(|suffix| &suffix.0) {
            match item {
                // After the executable, a word that reads like an assignment is an argument.
                ast::CommandPrefixOrSuffixItem::Word(word)
                | ast::CommandPrefixOrSuffixItem::AssignmentWord(_, word) => {
                    entries.push(SuffixEntry::Word(self.pieces(&word.value, false)?, word));
                }
                ast::CommandPrefixOrSuffixItem::ProcessSubstitution(_, subshell) => {
                    entries.push(SuffixEntry::ProcessSub(subshell));
                }
                ast::CommandPrefixOrSuffixItem::IoRedirect(_) => {}
            }
        }
        let arguments = entries
            .iter()
            .enumerate()
            .map(|(index, entry)| match entry {
                SuffixEntry::ProcessSub(_) => nested_shell::Argument::ProcessSubstitution(index),
                SuffixEntry::Word(pieces, _) => {
                    let value = literal::value(pieces, false).or_else(|| {
                        resolved_arguments
                            .get(index)
                            .and_then(super::static_word_value)
                            .map(str::to_owned)
                    });
                    let shape = || {
                        if self.known.is_no_option(pieces) {
                            super::process_path()
                        } else {
                            argument_shape::shape(pieces)
                        }
                    };
                    value.map_or_else(
                        || nested_shell::Argument::Unknown(shape()),
                        nested_shell::Argument::Literal,
                    )
                }
            })
            .collect();
        Ok((entries, arguments))
    }

    /// Extract the commands of the scripts that `command` hands to a shell: after `-c`, on the
    /// standard input (here-doc, here-string, pipe, `< <(...)`, `< file`), via `<(...)`, or to
    /// a builtin such as `trap`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn nested_shell(
        &mut self,
        command: &ast::SimpleCommand,
        executable: &ast::Word,
        resolved_executable: Option<&str>,
        resolved_arguments: &[ShellWord],
        id: ShellCommandId,
        piped_input: Option<&PipedInput>,
        context: WalkContext,
        depth: u16,
    ) -> Result<(), ShellAnalysisError> {
        let owned_name = if let Some(name) = resolved_executable {
            name.to_owned()
        } else {
            let Some(name) = literal::value(&self.pieces(&executable.value, false)?, false) else {
                return Ok(());
            };
            name
        };
        let name = owned_name.as_str();
        if !nested_shell::is_relevant(name) {
            return Ok(());
        }
        let (entries, arguments) = self.collect_nested_arguments(command, resolved_arguments)?;
        let nested = nested_shell::scripts_with_chdir(name, &arguments);
        let env_chdir = nested.chdir;
        if nested.runs_bash {
            self.check_bash_env(
                command,
                executable,
                &entries,
                nested.env_bash_env,
                env_chdir.as_ref(),
            )?;
        }
        for script in nested.scripts {
            let is_input_script = matches!(script, nested_shell::Script::Input(_));
            let Some(resolved) =
                self.resolve_nested_script(script, command, executable, &entries, piped_input)?
            else {
                continue;
            };
            if resolved.source.is_none()
                && let Some(word) = resolved.file_word
            {
                let active_chdir = self.active_chdir.clone();
                let path_chdir = if is_input_script {
                    // `< file` is opened by the outer shell before `env -C` changes directory.
                    None
                } else {
                    resolved.chdir.as_ref().or(active_chdir.as_ref())
                };
                let exec_chdir = resolved
                    .chdir
                    .as_ref()
                    .or(env_chdir.as_ref())
                    .or(active_chdir.as_ref());
                self.record_static_shell_file(
                    resolved.span_word,
                    &word,
                    resolved.language,
                    false,
                    resolved.option_position,
                    path_chdir,
                    exec_chdir,
                )?;
            }
            let before = self.commands.len();
            let prev_active_chdir = self.active_chdir.clone();
            let prev_cwd_may_change = self.flags.cwd_may_change;
            if let Some(chdir) = &env_chdir {
                self.flags.cwd_may_change = true;
                self.active_chdir = Some(merge_active_chdir(self.active_chdir.as_ref(), chdir));
            }
            let script_result = self.shell_script(
                resolved.source,
                resolved.language,
                resolved.span_word,
                id,
                context,
                depth,
            );
            self.active_chdir = prev_active_chdir;
            self.flags.cwd_may_change = prev_cwd_may_change;
            script_result?;
            // The shell adds an index and a line of the input to the script of `mapfile -C`.
            let takes_names = self.commands[before..].iter().any(|command| {
                super::static_word_value(&command.executable).is_some_and(builtins::takes_names)
            });
            if takes_names
                && matches!(resolved.language, nested_shell::Language::Same)
                && name != "trap"
            {
                self.unknown_name("");
            }
        }
        Ok(())
    }

    fn resolve_nested_script<'b>(
        &mut self,
        script: nested_shell::Script,
        command: &ast::SimpleCommand,
        executable: &'b ast::Word,
        entries: &[SuffixEntry<'b>],
        piped_input: Option<&PipedInput>,
    ) -> Result<Option<ResolvedNestedScript<'b>>, ShellAnalysisError> {
        let mut span_word = executable;
        let mut chdir = None;
        let (source, language, file_word, option_position) = match script {
            nested_shell::Script::Fixed(source, language) => (Some(source), language, None, false),
            nested_shell::Script::Argument(index, language) => {
                let source = match &entries[index] {
                    SuffixEntry::Word(pieces, _) => self.known.script(pieces, false),
                    SuffixEntry::ProcessSub(_) => None,
                };
                (source, language, None, false)
            }
            nested_shell::Script::ProcessSubstitution(index, language) => {
                let source = match &entries[index] {
                    SuffixEntry::ProcessSub(subshell) => {
                        self.produced_script_from_list(&subshell.list)?
                    }
                    SuffixEntry::Word(_, _) => None,
                };
                (source, language, None, false)
            }
            nested_shell::Script::File {
                index,
                language,
                option_position,
                chdir: file_chdir,
            } => {
                chdir = file_chdir;
                match &entries[index] {
                    SuffixEntry::Word(pieces, word) => {
                        span_word = word;
                        if literal::value(pieces, false).as_deref() == Some("/dev/null") {
                            (Some(String::new()), language, None, false)
                        } else {
                            (None, language, Some((*word).clone()), option_position)
                        }
                    }
                    SuffixEntry::ProcessSub(_) => (None, language, None, false),
                }
            }
            nested_shell::Script::Unknown => (None, nested_shell::Language::Same, None, false),
            nested_shell::Script::Input(language) => match self.input_script(command)? {
                StdinScript::Known(source) => (Some(source), language, None, false),
                StdinScript::Unknown { file_word } => (None, language, file_word, false),
                StdinScript::Inherited => match piped_input {
                    Some(PipedInput::Known(source)) => {
                        (Some(source.clone()), language, None, false)
                    }
                    Some(PipedInput::Unknown) => (None, language, None, false),
                    None => {
                        self.shell_input.is_read = true;
                        return Ok(None);
                    }
                },
            },
        };
        Ok(Some(ResolvedNestedScript {
            span_word,
            source,
            language,
            file_word,
            option_position,
            chdir,
        }))
    }

    /// Inspect any `BASH_ENV` startup file that a non-interactive Bash invocation will source.
    /// Statically resolvable paths are queued for `read`/`external_directory` preflight and
    /// analysis just like `--rcfile`; dynamic or unresolvable paths fail closed.
    fn check_bash_env(
        &mut self,
        command: &ast::SimpleCommand,
        executable: &ast::Word,
        entries: &[SuffixEntry<'_>],
        env_bash_env: nested_shell::EnvBashEnv,
        env_chdir: Option<&nested_shell::EnvChdir>,
    ) -> Result<(), ShellAnalysisError> {
        let active_chdir = self.active_chdir.clone();
        let effective_chdir = env_chdir.or(active_chdir.as_ref());
        match env_bash_env {
            nested_shell::EnvBashEnv::Cleared => return Ok(()),
            nested_shell::EnvBashEnv::Unknown => {
                return self.mark_bash_env_unresolved(executable);
            }
            nested_shell::EnvBashEnv::ArgIndex(idx) => {
                let Some(SuffixEntry::Word(pieces, word)) = entries.get(idx) else {
                    return self.mark_bash_env_unresolved(executable);
                };
                if let Some(full) = literal::value(pieces, false)
                    && let Some(path) = full.strip_prefix("BASH_ENV=")
                {
                    return self.record_bash_env_literal(word, path, effective_chdir);
                }
                if let Some(rhs) = word.value.strip_prefix("BASH_ENV=") {
                    let rhs_pieces = self.pieces(rhs, false)?;
                    return self.record_bash_env_pieces(word, &rhs_pieces, effective_chdir);
                }
                return self.mark_bash_env_unresolved(word);
            }
            nested_shell::EnvBashEnv::Inherited => {}
        }

        // Check prefix assignments on the command itself (`BASH_ENV=./init.sh bash -c true`).
        let prefix_bash_env = command
            .prefix
            .iter()
            .flat_map(|prefix| &prefix.0)
            .filter_map(|item| match item {
                ast::CommandPrefixOrSuffixItem::AssignmentWord(assignment, _)
                    if matches!(
                        &assignment.name,
                        ast::AssignmentName::VariableName(var) if var == "BASH_ENV"
                    ) =>
                {
                    Some(assignment)
                }
                _ => None,
            })
            .next_back();
        if let Some(assignment) = prefix_bash_env {
            return match &assignment.value {
                ast::AssignmentValue::Scalar(word) => {
                    let pieces = self.pieces(&word.value, false)?;
                    self.record_bash_env_pieces(word, &pieces, effective_chdir)
                }
                ast::AssignmentValue::Array(_) => self.mark_bash_env_unresolved(executable),
            };
        }

        // If `BASH_ENV` was assigned earlier in the same program (e.g. `export BASH_ENV=...; bash`),
        // inspect a single definite static value when pure or fail closed.
        if self.variables.is_assigned("BASH_ENV") {
            let single = self
                .definite
                .values_of("BASH_ENV")
                .filter(|vals| vals.len() == 1)
                .and_then(|vals| vals.iter().next().cloned());
            return if let Some(path) = single {
                self.record_bash_env_literal(executable, &path, effective_chdir)
            } else {
                self.mark_bash_env_unresolved(executable)
            };
        }
        Ok(())
    }

    fn record_bash_env_literal(
        &mut self,
        span_word: &ast::Word,
        path: &str,
        effective_chdir: Option<&nested_shell::EnvChdir>,
    ) -> Result<(), ShellAnalysisError> {
        if path.is_empty() || path == "/dev/null" {
            return Ok(());
        }
        let path_pieces = vec![WordPieceWithSource {
            piece: brush_parser::word::WordPiece::Text(path.to_owned()),
            start_index: 0,
            end_index: path.len(),
        }];
        self.record_bash_env_pieces(span_word, &path_pieces, effective_chdir)
    }

    fn record_bash_env_pieces(
        &mut self,
        span_word: &ast::Word,
        pieces: &[WordPieceWithSource],
        effective_chdir: Option<&nested_shell::EnvChdir>,
    ) -> Result<(), ShellAnalysisError> {
        if literal::value(pieces, false)
            .as_deref()
            .is_some_and(|val| val.is_empty() || val == "/dev/null")
        {
            return Ok(());
        }
        let before = self.dynamic_targets.static_shell_files.len();
        self.record_static_shell_file_from_pieces(
            span_word,
            pieces,
            nested_shell::Language::Bash,
            false,
            false,
            effective_chdir,
            effective_chdir,
        )?;
        let span = span_word
            .loc
            .as_ref()
            .map(|span| self.owned_span(span))
            .transpose()?
            .unwrap_or_default();
        if self.dynamic_targets.static_shell_files.len() > before {
            self.incomplete
                .push(ShellIncompleteReason::DynamicShellSource { span });
        } else {
            // Unresolvable `BASH_ENV` must never share a `DynamicShellSource` span with another
            // resolved file (e.g. `bash < ./safe.sh`); mark it explicitly unsupported.
            self.incomplete
                .push(ShellIncompleteReason::UnsupportedConstruct {
                    construct: "dynamic_bash_env".to_owned(),
                    span: Some(span),
                });
        }
        Ok(())
    }

    fn mark_bash_env_unresolved(
        &mut self,
        span_word: &ast::Word,
    ) -> Result<(), ShellAnalysisError> {
        let span = span_word
            .loc
            .as_ref()
            .map(|span| self.owned_span(span))
            .transpose()?
            .unwrap_or_default();
        self.incomplete
            .push(ShellIncompleteReason::UnsupportedConstruct {
                construct: "dynamic_bash_env".to_owned(),
                span: Some(span),
            });
        Ok(())
    }

    /// Record a `source <file>`, `sh < <file>`, `bash <file>`, `bash --rcfile <file>`, or
    /// `BASH_ENV=<file>` static file candidate when no prior potentially mutating command has run.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn record_static_shell_file(
        &mut self,
        span_word: &ast::Word,
        path_word: &ast::Word,
        language: nested_shell::Language,
        sourced: bool,
        option_position: bool,
        path_chdir: Option<&nested_shell::EnvChdir>,
        exec_chdir: Option<&nested_shell::EnvChdir>,
    ) -> Result<(), ShellAnalysisError> {
        if !self.flags.preamble_pure {
            return Ok(());
        }
        let pieces = self.pieces(&path_word.value, false)?;
        self.record_static_shell_file_from_pieces(
            span_word,
            &pieces,
            language,
            sourced,
            option_position,
            path_chdir,
            exec_chdir,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn record_static_shell_file_from_pieces(
        &mut self,
        span_word: &ast::Word,
        pieces: &[WordPieceWithSource],
        language: nested_shell::Language,
        sourced: bool,
        option_position: bool,
        path_chdir: Option<&nested_shell::EnvChdir>,
        exec_chdir: Option<&nested_shell::EnvChdir>,
    ) -> Result<(), ShellAnalysisError> {
        if !self.flags.preamble_pure {
            return Ok(());
        }
        // When `active_chdir` is set, `cwd_may_change` was set for `$PWD`/dynamic folders, while
        // relative literal paths behind a static `env -C` are rebased explicitly via `path_chdir`.
        let resolve_cwd_changed = self.flags.cwd_may_change && path_chdir.is_none();
        let Some((base, mut path)) =
            self.definite
                .resolve_static_file_path(pieces, self.known, resolve_cwd_changed)
        else {
            return Ok(());
        };
        if option_position
            && matches!(base, crate::definite_env::FolderBase::Literal(_))
            && path.starts_with('-')
        {
            return Ok(());
        }
        let resolved_exec_chdir = match exec_chdir {
            // Dynamic or empty `-C "$dir"`: fail closed because relative paths inside the script
            // depend on an unknown directory.
            Some(nested_shell::EnvChdir::Dynamic) => return Ok(()),
            Some(nested_shell::EnvChdir::Static(dir)) if dir.is_empty() => return Ok(()),
            Some(nested_shell::EnvChdir::Static(dir)) => Some(dir.clone()),
            None => None,
        };
        if let Some(chdir) = path_chdir {
            match chdir {
                nested_shell::EnvChdir::Dynamic => return Ok(()),
                nested_shell::EnvChdir::Static(dir) if dir.is_empty() => return Ok(()),
                nested_shell::EnvChdir::Static(dir) => match &base {
                    // Absolute path, `$HOME`/`~`, or `$PWD/...` (expanded by outer shell before
                    // `env -C` runs): script path is unaffected by `env -C`.
                    crate::definite_env::FolderBase::Literal(_) if path.starts_with('/') => {}
                    crate::definite_env::FolderBase::Home
                    | crate::definite_env::FolderBase::Pwd => {}
                    // Relative literal path behind `env -C dir`: rebase onto `dir`.
                    crate::definite_env::FolderBase::Literal(_) => {
                        let trimmed = path.strip_prefix("./").unwrap_or(&path);
                        path = format!("{}/{trimmed}", dir.trim_end_matches('/'));
                    }
                    crate::definite_env::FolderBase::TempDir => return Ok(()),
                },
            }
        }
        let span = span_word
            .loc
            .as_ref()
            .map(|span| self.owned_span(span))
            .transpose()?
            .unwrap_or_default();
        let command_span = self.current_command_span.unwrap_or(span);
        let posix = match language {
            nested_shell::Language::Posix => true,
            nested_shell::Language::Bash => false,
            nested_shell::Language::Same => self.options.sh_mode,
            nested_shell::Language::Other => return Ok(()),
        };
        self.dynamic_targets
            .static_shell_files
            .push(crate::definite_env::StaticShellFile {
                span,
                command_span,
                base,
                path,
                posix,
                sourced,
                exec_chdir: resolved_exec_chdir,
            });
        Ok(())
    }

    /// If `command` is a simple, certain text producer (`cat <<EOF`/`cat <<<`, plain `echo`, or
    /// simple `printf`) whose stdout is not redirected elsewhere, return the exact script text it
    /// writes to stdout.
    pub(super) fn produced_script(
        &self,
        command: &ast::Command,
    ) -> Result<Option<String>, ShellAnalysisError> {
        let ast::Command::Simple(simple) = command else {
            return Ok(None);
        };
        let Some(executable) = &simple.word_or_name else {
            return Ok(None);
        };
        // Reject if any redirection redirects stdout (fd 1) away from the pipe.
        if has_stdout_redirect(simple) {
            return Ok(None);
        }
        let exec_pieces = self.pieces(&executable.value, false)?;
        let Some(exec_name) = literal::value(&exec_pieces, false).or_else(|| {
            self.definite
                .resolve_word(&exec_pieces, false, !self.known.splits)
                .and_then(|mut resolved| (resolved.len() == 1).then(|| resolved.remove(0)))
        }) else {
            return Ok(None);
        };
        // Require an established producer: bare shell builtins (`echo`, `printf`) or standard
        // `cat` not shadowed by a shell function (and without a program-modified `PATH` for bare
        // `cat`). Arbitrary path-qualified binaries like `./echo` can emit any script at runtime.
        if self.shell_input.functions.contains(exec_name.as_str()) {
            return Ok(None);
        }
        let producer = match exec_name.as_str() {
            "echo" => "echo",
            "printf" => "printf",
            "cat" if !self.known.is_assigned("PATH") && !self.known.any => "cat",
            "/bin/cat" | "/usr/bin/cat" => "cat",
            _ => return Ok(None),
        };
        let mut arg_pieces = Vec::new();
        for item in simple.suffix.iter().flat_map(|suffix| &suffix.0) {
            match item {
                ast::CommandPrefixOrSuffixItem::Word(word)
                | ast::CommandPrefixOrSuffixItem::AssignmentWord(_, word) => {
                    arg_pieces.push(self.pieces(&word.value, false)?);
                }
                ast::CommandPrefixOrSuffixItem::ProcessSubstitution(_, _) => return Ok(None),
                ast::CommandPrefixOrSuffixItem::IoRedirect(_) => {}
            }
        }
        match producer {
            "cat" => {
                // Only `cat`, `cat -`, `cat --`, or `cat -- -` with a here-doc/here-string.
                let plain_stdin = arg_pieces.iter().all(|pieces| {
                    literal::value(pieces, false)
                        .is_some_and(|val| matches!(val.as_str(), "-" | "--"))
                });
                if !plain_stdin {
                    return Ok(None);
                }
                match self.input_script(simple)? {
                    StdinScript::Known(text) => Ok(Some(text)),
                    StdinScript::Inherited | StdinScript::Unknown { .. } => Ok(None),
                }
            }
            "echo" => Ok(self.echo_script(&arg_pieces)),
            "printf" => Ok(self.printf_script(&arg_pieces)),
            _ => Ok(None),
        }
    }

    /// Extract a certain script from a single-command subshell list (as in `<(echo '...')`).
    fn produced_script_from_list(
        &self,
        list: &ast::CompoundList,
    ) -> Result<Option<String>, ShellAnalysisError> {
        let [ast::CompoundListItem(and_or, ast::SeparatorOperator::Sequence)] = list.0.as_slice()
        else {
            return Ok(None);
        };
        if !and_or.additional.is_empty() {
            return Ok(None);
        }
        let [command] = and_or.first.seq.as_slice() else {
            return Ok(None);
        };
        self.produced_script(command)
    }

    fn echo_script(&self, args: &[Vec<WordPieceWithSource>]) -> Option<String> {
        let mut newline = true;
        let mut start = 0;
        if let Some(first) = args.first() {
            let first_val = literal::value(first, false);
            if first_val.as_deref() == Some("-n") {
                newline = false;
                start = 1;
            } else if first_val.as_deref().is_some_and(|val| val.starts_with('-'))
                || (first_val.is_none()
                    && nested_shell::can_be_option(&argument_shape::shape(first)))
            {
                // `-e`, `-E`, or dynamic option: output differs across shells.
                return None;
            }
        }
        let mut parts = Vec::new();
        for pieces in &args[start..] {
            if !matches!(
                argument_shape::shape(pieces),
                ShellArgumentShape::One { .. }
            ) {
                return None;
            }
            let text = self.known.script(pieces, false)?;
            // POSIX `echo` may interpret backslashes differently from Bash `echo`.
            if text.contains('\\') {
                return None;
            }
            parts.push(text);
        }
        let mut out = parts.join(" ");
        if newline {
            out.push('\n');
        }
        Some(out)
    }

    fn printf_script(&self, args: &[Vec<WordPieceWithSource>]) -> Option<String> {
        let index = usize::from(
            args.first()
                .is_some_and(|first| literal::value(first, false).as_deref() == Some("--")),
        );
        let format = literal::value(args.get(index)?, false)?;
        if format.starts_with('-') && index == 0 {
            return None;
        }
        let rest = &args[index + 1..];
        if matches!(format.as_str(), "%s" | "%s\\n") {
            let mut out = String::new();
            for pieces in rest {
                if !matches!(
                    argument_shape::shape(pieces),
                    ShellArgumentShape::One { .. }
                ) {
                    return None;
                }
                out.push_str(&self.known.script(pieces, false)?);
                if format == "%s\\n" {
                    out.push('\n');
                }
            }
            return Some(out);
        }
        if !rest.is_empty() {
            return None;
        }
        decode_simple_printf_literal(&format)
    }

    /// Note what `env NAME=value command` sets, and tell its words apart: a value stays in its
    /// word when it is plain text.
    pub(super) fn env_assignments(
        &mut self,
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
            let pieces = match words.get(place) {
                Some(Some(word)) => self.pieces(&word.value, false)?,
                _ => break,
            };
            match argument {
                ShellWord::Static { value, .. } => {
                    if matches!(value.as_str(), "-u" | "--unset" | "-C" | "--chdir") {
                        place += 1;
                    } else if !value.starts_with('-') && !value.contains('=') {
                        break;
                    } else {
                        self.assignment_word(&pieces);
                    }
                }
                ShellWord::Dynamic { shape, .. } => {
                    let one = argument_shape::shape(&self.known.quote_plain(&pieces));
                    self.env_value(&pieces, &one);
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

    /// What a command's own stdin redirections give it as its standard input.
    fn input_script(
        &self,
        command: &ast::SimpleCommand,
    ) -> Result<StdinScript, ShellAnalysisError> {
        let items = command
            .prefix
            .iter()
            .flat_map(|prefix| &prefix.0)
            .chain(command.suffix.iter().flat_map(|suffix| &suffix.0));
        let mut input = StdinScript::Inherited;
        for item in items {
            let ast::CommandPrefixOrSuffixItem::IoRedirect(redirect) = item else {
                continue;
            };
            // The last redirection of the standard input counts.
            match redirect {
                ast::IoRedirect::HereDocument(None | Some(0), document) => {
                    let text = if document.requires_expansion {
                        let (body, _) = join_lines(&document.doc.value);
                        self.known.script(&self.pieces(&body, true)?, true)
                    } else {
                        Some(document.doc.value.clone())
                    };
                    input =
                        text.map_or(StdinScript::Unknown { file_word: None }, StdinScript::Known);
                }
                ast::IoRedirect::HereString(None | Some(0), word) => {
                    let pieces = self.pieces(&word.value, false)?;
                    let text = matches!(
                        argument_shape::shape(&pieces),
                        ShellArgumentShape::One { .. }
                    )
                    .then(|| self.known.script(&pieces, false))
                    .flatten();
                    input =
                        text.map_or(StdinScript::Unknown { file_word: None }, StdinScript::Known);
                }
                ast::IoRedirect::File(
                    None | Some(0),
                    ast::IoFileRedirectKind::Read | ast::IoFileRedirectKind::ReadAndWrite,
                    ast::IoFileRedirectTarget::ProcessSubstitution(_, subshell),
                ) => {
                    input = self
                        .produced_script_from_list(&subshell.list)?
                        .map_or(StdinScript::Unknown { file_word: None }, StdinScript::Known);
                }
                ast::IoRedirect::File(
                    None | Some(0),
                    ast::IoFileRedirectKind::Read | ast::IoFileRedirectKind::ReadAndWrite,
                    ast::IoFileRedirectTarget::Filename(word),
                ) => {
                    let pieces = self.pieces(&word.value, false)?;
                    if literal::value(&pieces, false).as_deref() == Some("/dev/null") {
                        input = StdinScript::Known(String::new());
                    } else {
                        input = StdinScript::Unknown {
                            file_word: Some(word.clone()),
                        };
                    }
                }
                ast::IoRedirect::File(
                    None | Some(0),
                    ast::IoFileRedirectKind::DuplicateInput,
                    _,
                ) => {
                    input = StdinScript::Unknown { file_word: None };
                }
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
        if options.sh_mode && (source.contains("((") || source.contains("[[")) {
            self.evaluates_values();
        }
        let request = ShellAnalysisRequest {
            schema_version: self.request.schema_version,
            source,
            dialect: self.request.dialect,
            limits: self.request.limits,
        };
        let mut adapter = Adapter::new(&request, options, self.known);
        adapter.active_chdir.clone_from(&self.active_chdir);
        adapter.flags.cwd_may_change = self.flags.cwd_may_change;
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
            self.flags.may_create_symlink |= adapter.flags.may_create_symlink;
            self.evaluable_text.append(&adapter.evaluable_text);
            self.shell_input.append(&mut adapter.shell_input);
            self.variables
                .append(std::mem::take(&mut adapter.variables));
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

/// Merge a newly encountered `env -C`/`--chdir` directory onto any already-active chdir.
fn merge_active_chdir(
    current: Option<&nested_shell::EnvChdir>,
    next: &nested_shell::EnvChdir,
) -> nested_shell::EnvChdir {
    let nested_shell::EnvChdir::Static(next) = next else {
        return nested_shell::EnvChdir::Dynamic;
    };
    if next.is_empty() {
        return nested_shell::EnvChdir::Dynamic;
    }
    if next.starts_with('/') {
        return nested_shell::EnvChdir::Static(next.clone());
    }
    match current {
        None => nested_shell::EnvChdir::Static(next.clone()),
        Some(nested_shell::EnvChdir::Dynamic) => nested_shell::EnvChdir::Dynamic,
        Some(nested_shell::EnvChdir::Static(base)) if base.is_empty() => {
            nested_shell::EnvChdir::Dynamic
        }
        Some(nested_shell::EnvChdir::Static(base)) => {
            let trimmed = next.strip_prefix("./").unwrap_or(next);
            nested_shell::EnvChdir::Static(format!("{}/{trimmed}", base.trim_end_matches('/')))
        }
    }
}

/// Whether a command redirects stdout (fd 1) away from a pipe.
fn has_stdout_redirect(command: &ast::SimpleCommand) -> bool {
    command
        .prefix
        .iter()
        .flat_map(|prefix| &prefix.0)
        .chain(command.suffix.iter().flat_map(|suffix| &suffix.0))
        .any(|item| match item {
            ast::CommandPrefixOrSuffixItem::IoRedirect(redirect) => match redirect {
                ast::IoRedirect::OutputAndError(..) => true,
                ast::IoRedirect::File(None | Some(1), kind, _) => !matches!(
                    kind,
                    ast::IoFileRedirectKind::Read | ast::IoFileRedirectKind::DuplicateInput
                ),
                _ => false,
            },
            _ => false,
        })
}

/// Decode a simple `printf` format string containing no format specifiers other than `%%` and
/// only basic `\n`, `\t`, `\\` escapes.
fn decode_simple_printf_literal(format: &str) -> Option<String> {
    let mut out = String::with_capacity(format.len());
    let mut chars = format.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '%' => {
                if chars.next() == Some('%') {
                    out.push('%');
                } else {
                    return None;
                }
            }
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                '\\' => out.push('\\'),
                _ => return None,
            },
            other => out.push(other),
        }
    }
    Some(out)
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
