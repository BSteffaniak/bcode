#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Bounded shell command analysis behind Bcode-owned contracts.

mod argument_shape;
mod builtins;
mod expansions;
mod literal;
mod nested_shell;
mod nesting;
mod variables;
mod word_pieces;

use bcode_shell_command_analysis_models::{
    SHELL_ANALYSIS_SCHEMA_VERSION, ShellAnalysis, ShellAnalysisCompleteness,
    ShellAnalysisDiagnostic, ShellAnalysisError, ShellAnalysisErrorKind, ShellAnalysisLimitKind,
    ShellArgumentShape, ShellAssignment, ShellCommand, ShellCommandContext, ShellCommandId,
    ShellCommandMatchCandidate, ShellCommandMatchCandidateKind, ShellCommandRelation, ShellDialect,
    ShellExpansionKind, ShellFileDescriptor, ShellIncompleteReason, ShellPipelinePosition,
    ShellRedirection, ShellRedirectionKind, ShellSourceSpan, ShellWord,
};
use brush_parser::ast::{self, SourceLocation};
use brush_parser::word::{WordPiece, WordPieceWithSource};
use brush_parser::{Parser, ParserOptions, SourceSpan};
use std::collections::BTreeSet;
use std::io::Cursor;
use variables::Variables;

/// Analyze one complete shell program.
///
/// The program is read as Bash reads it. Every word that the shell expands is visited: arguments,
/// assignment values and subscripts, loop values, `case` subjects and patterns, the operands of
/// `[[ … ]]`, redirection targets, the bodies of here-documents with an unquoted delimiter,
/// arithmetic, and the operands of parameter expansions. So are the scripts that a command hands
/// to a shell, also behind a launcher such as `env`: after `sh -c`, in a here-document or
/// here-string that is the standard input of a shell, and those of `trap` and `mapfile -C`. The
/// commands found there are extracted like any other, and so are those of a function, where it is
/// defined; a call of it is a command with its name. What is not visited is an error or makes the
/// result [incomplete](ShellAnalysisCompleteness::Incomplete).
///
/// Some things depend on values that are known only at runtime, and are taken as harmless:
///
/// * A variable in arithmetic is evaluated in turn, and a value such as `name[$(command)]` runs a
///   command. The result is incomplete when the program itself contains such text.
/// * A variable in the script of `sh -c "…$name…"` becomes part of the script. It is accepted when
///   the program sets it only to plain text, numbers and `$(mktemp …)`, or not at all, so that it
///   comes from the environment.
/// * For the same variables, `env NAME=$name command` is one word before the command, and
///   `sh "$name" argument` runs a file when the value does not begin with a dash.
///
/// # Errors
///
/// Returns an error when:
///
/// * the request schema is unsupported;
/// * the source exceeds its configured byte limit;
/// * shell syntax is invalid, including inside a command substitution (in the script of a nested
///   shell it makes the result incomplete instead);
/// * substitutions, brackets or compound commands are nested deeper than the parser can take;
/// * a visited word cannot be parsed;
/// * the inside of a parameter or arithmetic expansion is reached at or beyond the nesting depth
///   limit, or a `[[ … ]]` expression goes beyond it (limits exceeded elsewhere during traversal
///   mark the result incomplete instead); or
/// * parser source locations are missing or cannot be represented safely.
pub fn analyze(
    request: &bcode_shell_command_analysis_models::ShellAnalysisRequest,
) -> Result<ShellAnalysis, ShellAnalysisError> {
    if request.schema_version != SHELL_ANALYSIS_SCHEMA_VERSION {
        return Err(error(
            request.dialect,
            ShellAnalysisErrorKind::UnsupportedSchema,
            format!(
                "unsupported shell analysis schema version {}; expected {}",
                request.schema_version, SHELL_ANALYSIS_SCHEMA_VERSION
            ),
        ));
    }
    if request.source.len() > request.limits.max_source_bytes as usize {
        return Err(error(
            request.dialect,
            ShellAnalysisErrorKind::SourceLimitExceeded,
            format!(
                "shell source is {} bytes; maximum is {} bytes",
                request.source.len(),
                request.limits.max_source_bytes
            ),
        ));
    }

    let options = parser_options(false);
    let program = parse(request.dialect, &request.source, &options)?;
    // The first walk collects what the program puts into its variables, for the second one.
    let trusted = Variables::trusted();
    let mut collector = Adapter::new(request, options.clone(), &trusted);
    collector.program(&program)?;
    let mut known = collector.variables;
    loop {
        let mut adapter = Adapter::new(request, options.clone(), &known);
        adapter.program(&program)?;
        let found = std::mem::take(&mut adapter.variables);
        if !found.has_more_unknown(&known) {
            if adapter.evaluates_values && adapter.evaluable_text.runs_commands() {
                adapter.mark_unsupported("substitution_in_subscript_text", None);
            }
            if adapter.shell_input.can_be_script() {
                adapter.mark_unsupported("script_from_outer_input", None);
            }
            return Ok(adapter.finish());
        }
        // Judged by their values, more variables can be set. This happens twice at most.
        known.append(found);
    }
}

/// Parse a program whose nesting the parser can take.
fn parse(
    dialect: ShellDialect,
    source: &str,
    options: &ParserOptions,
) -> Result<ast::Program, ShellAnalysisError> {
    if let Some(excess) = nesting::excess(source, options) {
        return Err(error(dialect, ShellAnalysisErrorKind::Parser, excess));
    }
    Parser::new(Cursor::new(source.as_bytes()), options)
        .parse_program()
        .map_err(|parse_error| {
            error(
                dialect,
                ShellAnalysisErrorKind::Syntax,
                parse_error.to_string(),
            )
        })
}

/// How to read the language of `sh`, or else that of Bash.
fn parser_options(posix: bool) -> ParserOptions {
    ParserOptions {
        enable_extended_globbing: false,
        posix_mode: posix,
        sh_mode: posix,
        tilde_expansion_at_word_start: true,
        tilde_expansion_after_colon: false,
        ..ParserOptions::default()
    }
}

const fn error(
    dialect: ShellDialect,
    kind: ShellAnalysisErrorKind,
    message: String,
) -> ShellAnalysisError {
    ShellAnalysisError {
        kind,
        message,
        dialect,
        span: None,
    }
}

/// Which commands could read a script from the here-document or here-string of another one.
#[derive(Default)]
struct ShellInput {
    /// Whether a shell reads the input that it inherits.
    is_read: bool,
    /// Whether something around commands has such an input: a group, a loop, a command that runs
    /// a script which reads its input, or the program itself by `exec`.
    of_group: bool,
    /// The names of the functions.
    functions: BTreeSet<String>,
    /// The names of the commands with such an input.
    of_commands: BTreeSet<String>,
}

impl ShellInput {
    fn append(&mut self, other: &mut Self) {
        self.is_read |= other.is_read;
        self.of_group |= other.of_group;
        self.functions.append(&mut other.functions);
        self.of_commands.append(&mut other.of_commands);
    }

    fn can_be_script(&self) -> bool {
        self.is_read && (self.of_group || !self.functions.is_disjoint(&self.of_commands))
    }
}

#[derive(Clone, Copy)]
struct WalkContext {
    relation: ShellCommandRelation,
    parent_id: Option<ShellCommandId>,
    conditional: bool,
    background: bool,
    loop_depth: u16,
    substitution_depth: u16,
}

impl Default for WalkContext {
    fn default() -> Self {
        Self {
            relation: ShellCommandRelation::Root,
            parent_id: None,
            conditional: false,
            background: false,
            loop_depth: 0,
            substitution_depth: 0,
        }
    }
}

struct Adapter<'a> {
    request: &'a bcode_shell_command_analysis_models::ShellAnalysisRequest,
    options: ParserOptions,
    /// What the whole program puts into its variables, also in the adapter of a nested script.
    known: &'a Variables,
    /// The variables that this walk found to be set.
    variables: Variables,
    /// Whether something evaluates the values of variables or arguments as arithmetic.
    evaluates_values: bool,
    /// The text that would run a command when it is evaluated as arithmetic.
    evaluable_text: literal::EvaluableText,
    shell_input: ShellInput,
    char_to_byte: Vec<usize>,
    commands: Vec<ShellCommand>,
    redirections: Vec<ShellRedirection>,
    incomplete: Vec<ShellIncompleteReason>,
    diagnostics: Vec<ShellAnalysisDiagnostic>,
    nodes: u32,
}

impl<'a> Adapter<'a> {
    fn new(
        request: &'a bcode_shell_command_analysis_models::ShellAnalysisRequest,
        options: ParserOptions,
        known: &'a Variables,
    ) -> Self {
        let mut char_to_byte = request
            .source
            .char_indices()
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        char_to_byte.push(request.source.len());
        Self {
            request,
            options,
            known,
            variables: Variables::default(),
            evaluates_values: false,
            evaluable_text: literal::EvaluableText::default(),
            shell_input: ShellInput::default(),
            char_to_byte,
            commands: Vec::new(),
            redirections: Vec::new(),
            incomplete: Vec::new(),
            diagnostics: Vec::new(),
            nodes: 0,
        }
    }

    fn finish(self) -> ShellAnalysis {
        ShellAnalysis {
            schema_version: SHELL_ANALYSIS_SCHEMA_VERSION,
            dialect: self.request.dialect,
            source: self.request.source.clone(),
            commands: self.commands,
            redirections: self.redirections,
            completeness: if self.incomplete.is_empty() {
                ShellAnalysisCompleteness::Complete
            } else {
                ShellAnalysisCompleteness::Incomplete {
                    reasons: self.incomplete,
                }
            },
            diagnostics: self.diagnostics,
        }
    }

    fn visit_node(&mut self, depth: u16) {
        self.nodes = self.nodes.saturating_add(1);
        if self.nodes == self.request.limits.max_nodes.saturating_add(1) {
            self.incomplete.push(ShellIncompleteReason::LimitExceeded {
                limit: ShellAnalysisLimitKind::Nodes,
                maximum: self.request.limits.max_nodes,
            });
        }
        if depth > self.request.limits.max_nesting_depth
            && !self.incomplete.iter().any(|reason| {
                matches!(
                    reason,
                    ShellIncompleteReason::LimitExceeded {
                        limit: ShellAnalysisLimitKind::NestingDepth,
                        ..
                    }
                )
            })
        {
            self.incomplete.push(ShellIncompleteReason::LimitExceeded {
                limit: ShellAnalysisLimitKind::NestingDepth,
                maximum: u32::from(self.request.limits.max_nesting_depth),
            });
        }
    }

    const fn should_stop(&self, depth: u16) -> bool {
        self.nodes > self.request.limits.max_nodes || depth > self.request.limits.max_nesting_depth
    }

    fn program(&mut self, program: &ast::Program) -> Result<(), ShellAnalysisError> {
        for list in &program.complete_commands {
            self.compound_list(list, WalkContext::default(), 0)?;
        }
        Ok(())
    }

    fn compound_list(
        &mut self,
        list: &ast::CompoundList,
        context: WalkContext,
        depth: u16,
    ) -> Result<(), ShellAnalysisError> {
        self.visit_node(depth);
        if self.should_stop(depth) {
            return Ok(());
        }
        for ast::CompoundListItem(and_or, separator) in &list.0 {
            let mut item_context = context;
            item_context.background = matches!(separator, ast::SeparatorOperator::Async);
            self.and_or_list(and_or, item_context, depth.saturating_add(1))?;
        }
        Ok(())
    }

    fn and_or_list(
        &mut self,
        list: &ast::AndOrList,
        context: WalkContext,
        depth: u16,
    ) -> Result<(), ShellAnalysisError> {
        self.visit_node(depth);
        if self.should_stop(depth) {
            return Ok(());
        }
        let conditional = !list.additional.is_empty();
        for (_, pipeline) in list {
            let mut pipeline_context = context;
            pipeline_context.conditional |= conditional;
            self.pipeline(pipeline, pipeline_context, depth.saturating_add(1))?;
        }
        Ok(())
    }

    fn pipeline(
        &mut self,
        pipeline: &ast::Pipeline,
        context: WalkContext,
        depth: u16,
    ) -> Result<(), ShellAnalysisError> {
        self.visit_node(depth);
        if self.should_stop(depth) {
            return Ok(());
        }
        let count = u16::try_from(pipeline.seq.len()).unwrap_or(u16::MAX);
        for (index, command) in pipeline.seq.iter().enumerate() {
            let mut command_context = context;
            command_context.conditional |= pipeline.seq.len() > 1;
            self.command(
                command,
                command_context,
                (pipeline.seq.len() > 1).then_some(ShellPipelinePosition {
                    index: u16::try_from(index).unwrap_or(u16::MAX),
                    count,
                    negated: pipeline.bang,
                }),
                depth.saturating_add(1),
            )?;
        }
        Ok(())
    }

    fn command(
        &mut self,
        command: &ast::Command,
        context: WalkContext,
        pipeline: Option<ShellPipelinePosition>,
        depth: u16,
    ) -> Result<(), ShellAnalysisError> {
        self.visit_node(depth);
        if self.should_stop(depth) {
            return Ok(());
        }
        match command {
            ast::Command::Simple(simple) => self.simple_command(simple, context, pipeline, depth),
            ast::Command::Compound(compound, redirects) => {
                self.compound_command(compound, context, depth.saturating_add(1))?;
                if let Some(redirects) = redirects {
                    self.redirections_of_group(redirects, context, depth)?;
                }
                Ok(())
            }
            ast::Command::Function(function) => {
                self.function_name(function);
                self.compound_command(&function.body.0, context, depth.saturating_add(1))?;
                if let Some(redirects) = &function.body.1 {
                    self.redirections_of_group(redirects, context, depth)?;
                }
                Ok(())
            }
            ast::Command::ExtendedTest(test, redirects) => {
                self.extended_test(&test.expr, context, depth)?;
                if let Some(redirects) = redirects {
                    self.redirections_of_group(redirects, context, depth)?;
                }
                Ok(())
            }
        }
    }

    fn compound_command(
        &mut self,
        command: &ast::CompoundCommand,
        mut context: WalkContext,
        depth: u16,
    ) -> Result<(), ShellAnalysisError> {
        match command {
            ast::CompoundCommand::Arithmetic(command) => {
                let source = self.source_slice(self.owned_span(&command.loc)?)?;
                if word_pieces::is_arithmetic_command(source) {
                    self.arithmetic(&command.expr.value, None, context, depth)?;
                } else {
                    // With space between two of the parentheses, they are subshells.
                    let commands = source[1..source.len() - 1].to_owned();
                    let relation = ShellCommandRelation::Nested;
                    let options = self.options.clone();
                    self.script(commands, options, relation, None, context, depth)?;
                }
            }
            ast::CompoundCommand::ArithmeticForClause(command) => {
                for expression in [&command.initializer, &command.condition, &command.updater]
                    .into_iter()
                    .flatten()
                {
                    self.arithmetic(&expression.value, None, context, depth)?;
                }
                context.relation = ShellCommandRelation::Nested;
                context.loop_depth = context.loop_depth.saturating_add(1);
                self.compound_list(&command.body.list, context, depth)?;
            }
            ast::CompoundCommand::BraceGroup(command) => {
                context.relation = ShellCommandRelation::Nested;
                self.compound_list(&command.list, context, depth)?;
            }
            ast::CompoundCommand::Subshell(command) => {
                let source = self.source_slice(self.owned_span(&command.loc)?)?;
                if word_pieces::is_arithmetic_command(source) {
                    self.mark_unsupported("subshells_as_arithmetic", Some(&command.loc));
                }
                context.relation = ShellCommandRelation::Nested;
                self.compound_list(&command.list, context, depth)?;
            }
            ast::CompoundCommand::ForClause(command) => {
                self.loop_values(command)?;
                for value in command.values.iter().flatten() {
                    self.expansions(&value.value, false, None, context, depth)?;
                }
                context.relation = ShellCommandRelation::Nested;
                context.loop_depth = context.loop_depth.saturating_add(1);
                self.compound_list(&command.body.list, context, depth)?;
            }
            ast::CompoundCommand::CaseClause(command) => {
                self.expansions(&command.value.value, false, None, context, depth)?;
                context.relation = ShellCommandRelation::Nested;
                context.conditional = true;
                for item in &command.cases {
                    for pattern in &item.patterns {
                        self.expansions(&pattern.value, false, None, context, depth)?;
                    }
                    if let Some(list) = &item.cmd {
                        self.compound_list(list, context, depth)?;
                    }
                }
            }
            ast::CompoundCommand::IfClause(command) => {
                context.relation = ShellCommandRelation::Nested;
                context.conditional = true;
                self.compound_list(&command.condition, context, depth)?;
                self.compound_list(&command.then, context, depth)?;
                if let Some(elses) = &command.elses {
                    for else_clause in elses {
                        if let Some(condition) = &else_clause.condition {
                            self.compound_list(condition, context, depth)?;
                        }
                        self.compound_list(&else_clause.body, context, depth)?;
                    }
                }
            }
            ast::CompoundCommand::WhileClause(command)
            | ast::CompoundCommand::UntilClause(command) => {
                context.relation = ShellCommandRelation::Nested;
                context.conditional = true;
                context.loop_depth = context.loop_depth.saturating_add(1);
                self.compound_list(&command.0, context, depth)?;
                self.compound_list(&command.1.list, context, depth)?;
            }
            ast::CompoundCommand::Coprocess(command) => {
                if let Some(name) = &command.name {
                    self.assign_unknown(&name.value);
                }
                context.relation = ShellCommandRelation::Nested;
                context.background = true;
                self.command(&command.body, context, None, depth)?;
            }
        }
        Ok(())
    }

    /// Note what one command does to the certainty of the analysis.
    fn note_command(
        &mut self,
        command: &ast::SimpleCommand,
        executable: &ast::Word,
        executable_word: &ShellWord,
        arguments: &[ShellWord],
    ) {
        let executable_dynamic = matches!(executable_word, ShellWord::Dynamic { .. });
        if executable_dynamic {
            self.incomplete
                .push(ShellIncompleteReason::DynamicExecutable {
                    span: executable_word.span(),
                });
        }
        let executable_value = static_word_value(executable_word);
        if matches!(executable_value, Some("eval" | "." | "source")) {
            self.incomplete
                .push(ShellIncompleteReason::DynamicShellSource {
                    span: executable_word.span(),
                });
        }
        // Bash takes `--` after `time` for the end of its options, and the parser for a command.
        if executable_value == Some("--") {
            self.mark_unsupported("time_separator", executable.loc.as_ref());
        }
        self.alias(executable, executable_word, arguments);
        let words = std::iter::once(executable_word)
            .chain(arguments)
            .filter_map(static_word_value)
            .collect::<Vec<_>>();
        self.builtin(&words);
        let has_input = has_text_input(command);
        if has_input {
            self.shell_input.of_group |= words.contains(&"exec");
            self.shell_input
                .of_commands
                .extend(words.into_iter().map(str::to_owned));
        }
    }

    /// The redirections of a group, a loop or a function.
    fn redirections_of_group(
        &mut self,
        redirects: &ast::RedirectList,
        context: WalkContext,
        depth: u16,
    ) -> Result<(), ShellAnalysisError> {
        for redirect in &redirects.0 {
            self.shell_input.of_group |= is_text_input(redirect);
            self.redirection(redirect, None, depth)?;
            self.redirection_expansions(redirect, None, context, depth)?;
        }
        Ok(())
    }

    /// Note a function whose name is unusual, or that of a command whose result is taken as known.
    /// Any other needs no note: its commands are visited where it is defined, with the values of
    /// `$1` and `$@` as unknown, and a call is a command with its name.
    fn function_name(&mut self, function: &ast::FunctionDefinition) {
        let name = function.fname.value.as_str();
        self.shell_input.functions.insert(name.to_owned());
        let is_plain = name.starts_with(|first: char| first.is_ascii_alphabetic() || first == '_')
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-.:".contains(&byte));
        if !is_plain || name == variables::KNOWN_COMMAND {
            self.mark_unsupported("function_definition", function.location().as_ref());
        }
    }

    /// Note a definition of an alias. `alias` alone, or with names, only prints.
    fn alias(&mut self, executable: &ast::Word, name: &ShellWord, arguments: &[ShellWord]) {
        let is_alias = |word: &ShellWord| static_word_value(word) == Some("alias");
        let is_launched = static_word_value(name).is_some_and(nested_shell::is_launcher)
            && arguments.iter().any(is_alias);
        let defines = |word: &ShellWord| {
            static_word_value(word).is_none_or(|definition| definition.contains('='))
        };
        if (is_alias(name) || is_launched) && arguments.iter().any(defines) {
            self.mark_unsupported("alias_definition", executable.loc.as_ref());
        }
    }

    fn simple_command(
        &mut self,
        command: &ast::SimpleCommand,
        context: WalkContext,
        pipeline: Option<ShellPipelinePosition>,
        depth: u16,
    ) -> Result<(), ShellAnalysisError> {
        let Some(executable) = &command.word_or_name else {
            self.simple_items(command, None, depth)?;
            self.command_item_substitutions(command, None, context, depth)?;
            return Ok(());
        };
        if self.commands.len() >= self.request.limits.max_commands as usize {
            self.incomplete.push(ShellIncompleteReason::LimitExceeded {
                limit: ShellAnalysisLimitKind::Commands,
                maximum: self.request.limits.max_commands,
            });
            return Ok(());
        }
        let id = ShellCommandId(u32::try_from(self.commands.len()).unwrap_or(u32::MAX));
        let mut bounds = executable
            .loc
            .as_ref()
            .map(|span| (span.start.index, span.end.index));
        let mut arguments = Vec::new();
        let mut assignments = Vec::new();
        let mut redirects = Vec::new();
        if let Some(prefix) = &command.prefix {
            self.collect_items(
                &prefix.0,
                false,
                id,
                &mut bounds,
                &mut arguments,
                &mut assignments,
                &mut redirects,
                depth,
            )?;
        }
        if let Some(suffix) = &command.suffix {
            self.collect_items(
                &suffix.0,
                true,
                id,
                &mut bounds,
                &mut arguments,
                &mut assignments,
                &mut redirects,
                depth,
            )?;
        }
        let span = self.owned_bounds(bounds.ok_or_else(|| {
            error(
                self.request.dialect,
                ShellAnalysisErrorKind::Parser,
                "parser omitted source span for executable command".to_owned(),
            )
        })?)?;
        let source = self.source_slice(span)?.trim().to_owned();
        let executable_word = self.word(executable)?;
        self.env_assignments(command, &executable_word, &mut arguments)?;
        self.assigning_builtin(command, executable)?;
        self.note_command(command, executable, &executable_word, &arguments);
        let command_context = ShellCommandContext {
            pipeline,
            conditional: context.conditional,
            background: context.background,
            loop_depth: context.loop_depth,
            substitution_depth: context.substitution_depth,
        };
        let match_candidates =
            command_match_candidates(&source, &executable_word, &arguments, &assignments);
        self.commands.push(ShellCommand {
            id,
            parent_id: context.parent_id,
            relation: context.relation,
            span,
            source,
            executable: executable_word,
            arguments,
            assignments,
            context: command_context,
            match_candidates,
        });
        self.redirections.extend(redirects);
        self.expansions(&executable.value, false, Some(id), context, depth)?;
        self.command_item_substitutions(command, Some(id), context, depth)?;
        let was_read = std::mem::take(&mut self.shell_input.is_read);
        self.nested_shell(command, executable, id, context, depth)?;
        // A shell in the script, or this one, reads the input by another way than as its script.
        self.shell_input.of_group |= self.shell_input.is_read && has_text_input(command);
        self.shell_input.is_read |= was_read;
        Ok(())
    }

    fn command_item_substitutions(
        &mut self,
        command: &ast::SimpleCommand,
        id: Option<ShellCommandId>,
        context: WalkContext,
        depth: u16,
    ) -> Result<(), ShellAnalysisError> {
        for item in command
            .prefix
            .iter()
            .flat_map(|prefix| &prefix.0)
            .chain(command.suffix.iter().flat_map(|suffix| &suffix.0))
        {
            match item {
                ast::CommandPrefixOrSuffixItem::Word(word) => {
                    self.expansions(&word.value, false, id, context, depth)?;
                }
                ast::CommandPrefixOrSuffixItem::AssignmentWord(assignment, _) => {
                    self.assignment_expansions(assignment, id, context, depth)?;
                }
                ast::CommandPrefixOrSuffixItem::IoRedirect(redirect) => {
                    self.redirection_expansions(redirect, id, context, depth)?;
                }
                // Visited where the items are collected.
                ast::CommandPrefixOrSuffixItem::ProcessSubstitution(_, _) => {}
            }
        }
        Ok(())
    }

    fn simple_items(
        &mut self,
        command: &ast::SimpleCommand,
        command_id: Option<ShellCommandId>,
        depth: u16,
    ) -> Result<(), ShellAnalysisError> {
        for item in command
            .prefix
            .iter()
            .flat_map(|prefix| &prefix.0)
            .chain(command.suffix.iter().flat_map(|suffix| &suffix.0))
        {
            match item {
                ast::CommandPrefixOrSuffixItem::IoRedirect(redirect) => {
                    self.redirection(redirect, command_id, depth)?;
                }
                ast::CommandPrefixOrSuffixItem::ProcessSubstitution(_, command) => {
                    self.process_substitution(command, command_id, depth)?;
                }
                ast::CommandPrefixOrSuffixItem::Word(_)
                | ast::CommandPrefixOrSuffixItem::AssignmentWord(_, _) => {}
            }
        }
        self.visit_node(depth);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_items(
        &mut self,
        items: &[ast::CommandPrefixOrSuffixItem],
        in_suffix: bool,
        command_id: ShellCommandId,
        bounds: &mut Option<(usize, usize)>,
        arguments: &mut Vec<ShellWord>,
        assignments: &mut Vec<ShellAssignment>,
        redirects: &mut Vec<ShellRedirection>,
        depth: u16,
    ) -> Result<(), ShellAnalysisError> {
        for item in items {
            match item {
                ast::CommandPrefixOrSuffixItem::Word(word) => {
                    extend_bounds(bounds, word.loc.as_ref());
                    arguments.push(self.word(word)?);
                }
                ast::CommandPrefixOrSuffixItem::AssignmentWord(assignment, word) => {
                    extend_bounds(bounds, Some(&assignment.loc));
                    if in_suffix {
                        arguments.push(self.assignment_argument(assignment, word)?);
                    } else {
                        assignments.push(self.assignment(assignment)?);
                    }
                }
                ast::CommandPrefixOrSuffixItem::IoRedirect(redirect) => {
                    if self.redirections.len().saturating_add(redirects.len())
                        >= self.request.limits.max_redirections as usize
                    {
                        if !self.incomplete.iter().any(|reason| {
                            matches!(
                                reason,
                                ShellIncompleteReason::LimitExceeded {
                                    limit: ShellAnalysisLimitKind::Redirections,
                                    ..
                                }
                            )
                        }) {
                            self.incomplete.push(ShellIncompleteReason::LimitExceeded {
                                limit: ShellAnalysisLimitKind::Redirections,
                                maximum: self.request.limits.max_redirections,
                            });
                        }
                        continue;
                    }
                    if let Some(process) = process_target(redirect) {
                        extend_bounds(bounds, process.location().as_ref());
                        self.process_substitution(process, Some(command_id), depth)?;
                        continue;
                    }
                    let converted = self.convert_redirection(redirect, Some(command_id))?;
                    extend_owned_bounds(bounds, converted.span, &self.char_to_byte);
                    redirects.push(converted);
                }
                ast::CommandPrefixOrSuffixItem::ProcessSubstitution(_, command) => {
                    let span = command.location();
                    extend_bounds(bounds, span.as_ref());
                    arguments.push(ShellWord::Dynamic {
                        shape: process_path(),
                        expansions: vec![ShellExpansionKind::Process],
                        span: span
                            .as_ref()
                            .map(|span| self.owned_span(span))
                            .transpose()?
                            .unwrap_or_default(),
                    });
                    self.process_substitution(command, Some(command_id), depth)?;
                }
            }
        }
        Ok(())
    }

    fn process_substitution(
        &mut self,
        command: &ast::SubshellCommand,
        parent_id: Option<ShellCommandId>,
        depth: u16,
    ) -> Result<(), ShellAnalysisError> {
        let context = WalkContext {
            relation: ShellCommandRelation::ProcessSubstitution,
            parent_id,
            substitution_depth: 1,
            ..WalkContext::default()
        };
        self.compound_list(&command.list, context, depth.saturating_add(1))
    }

    /// The argument that a word after the executable is, though it reads like an assignment.
    fn assignment_argument(
        &self,
        assignment: &ast::Assignment,
        word: &ast::Word,
    ) -> Result<ShellWord, ShellAnalysisError> {
        if let ast::AssignmentValue::Scalar(_) = &assignment.value {
            return self.word(word);
        }
        Ok(ShellWord::Dynamic {
            shape: ShellArgumentShape::One {
                prefix: format!("{}=(", assignment_name(&assignment.name)),
                suffix: String::new(),
            },
            expansions: vec![ShellExpansionKind::Pattern],
            span: self.owned_span(&assignment.loc)?,
        })
    }

    fn assignment(
        &self,
        assignment: &ast::Assignment,
    ) -> Result<ShellAssignment, ShellAnalysisError> {
        let name = assignment_name(&assignment.name);
        let value = match &assignment.value {
            ast::AssignmentValue::Scalar(word) => self.word(word)?,
            ast::AssignmentValue::Array(_) => ShellWord::Dynamic {
                shape: ShellArgumentShape::Many,
                expansions: vec![ShellExpansionKind::Pattern],
                span: self.owned_span(&assignment.loc)?,
            },
        };
        Ok(ShellAssignment {
            name,
            value,
            span: self.owned_span(&assignment.loc)?,
        })
    }

    fn word(&self, word: &ast::Word) -> Result<ShellWord, ShellAnalysisError> {
        let span = word
            .loc
            .as_ref()
            .map(|span| self.owned_span(span))
            .transpose()?
            .unwrap_or_default();
        let pieces = self.pieces(&word.value, false)?;
        if let Some(value) = literal::value(&pieces, false) {
            return Ok(ShellWord::Static { value, span });
        }
        let mut expansions = Vec::new();
        collect_expansions(&pieces, &mut expansions);
        if literal::has_pattern(&pieces) || literal::has_brace_list(&pieces) {
            expansions.push(ShellExpansionKind::Pattern);
        }
        expansions.sort_unstable_by_key(|kind| *kind as u8);
        expansions.dedup();
        Ok(ShellWord::Dynamic {
            shape: argument_shape::shape(&pieces),
            expansions,
            span,
        })
    }

    fn redirection(
        &mut self,
        redirect: &ast::IoRedirect,
        command_id: Option<ShellCommandId>,
        depth: u16,
    ) -> Result<(), ShellAnalysisError> {
        if self.redirections.len() >= self.request.limits.max_redirections as usize {
            self.incomplete.push(ShellIncompleteReason::LimitExceeded {
                limit: ShellAnalysisLimitKind::Redirections,
                maximum: self.request.limits.max_redirections,
            });
            return Ok(());
        }
        if let Some(process) = process_target(redirect) {
            return self.process_substitution(process, command_id, depth);
        }
        let converted = self.convert_redirection(redirect, command_id)?;
        self.redirections.push(converted);
        Ok(())
    }

    fn convert_redirection(
        &mut self,
        redirect: &ast::IoRedirect,
        command_id: Option<ShellCommandId>,
    ) -> Result<ShellRedirection, ShellAnalysisError> {
        match redirect {
            ast::IoRedirect::File(fd, kind, target) => {
                let (target_word, static_path) = match target {
                    ast::IoFileRedirectTarget::Filename(word)
                    | ast::IoFileRedirectTarget::Duplicate(word) => {
                        let owned = self.word(word)?;
                        let path = static_word_value(&owned).map(str::to_owned);
                        (owned, path)
                    }
                    ast::IoFileRedirectTarget::Fd(fd) => {
                        let value = fd.to_string();
                        (
                            ShellWord::Static {
                                value: value.clone(),
                                span: ShellSourceSpan::default(),
                            },
                            Some(value),
                        )
                    }
                    // Its commands are visited in place of this; there is no file to judge.
                    ast::IoFileRedirectTarget::ProcessSubstitution(_, _) => (
                        ShellWord::Dynamic {
                            shape: process_path(),
                            expansions: vec![ShellExpansionKind::Process],
                            span: ShellSourceSpan::default(),
                        },
                        None,
                    ),
                };
                let target_span = target_word.span();
                Ok(ShellRedirection {
                    command_id,
                    kind: file_redirection_kind(kind, static_path.as_deref()),
                    source_fd: owned_fd(*fd),
                    target: target_word,
                    static_path,
                    span: self.redirection_span(target_span),
                })
            }
            ast::IoRedirect::HereDocument(fd, document) => {
                // After `((`, the parser takes `<<` for an operator and what follows for commands.
                // A body that it did read is empty or ends its last line.
                let body = document.doc.value.as_str();
                if body == "\n" || (!body.is_empty() && !body.ends_with('\n')) {
                    self.mark_unsupported("here_document_in_parentheses", None);
                }
                let target = self.word(&document.here_end)?;
                let target_span = target.span();
                Ok(ShellRedirection {
                    command_id,
                    kind: ShellRedirectionKind::HereDocument,
                    source_fd: owned_fd(*fd),
                    static_path: static_word_value(&target).map(str::to_owned),
                    target,
                    span: self.redirection_span(target_span),
                })
            }
            ast::IoRedirect::HereString(fd, word) => {
                let target = self.word(word)?;
                let target_span = target.span();
                Ok(ShellRedirection {
                    command_id,
                    kind: ShellRedirectionKind::HereString,
                    source_fd: owned_fd(*fd),
                    static_path: None,
                    target,
                    span: self.redirection_span(target_span),
                })
            }
            ast::IoRedirect::OutputAndError(word, append) => {
                let target = self.word(word)?;
                let target_span = target.span();
                Ok(ShellRedirection {
                    command_id,
                    kind: if *append {
                        ShellRedirectionKind::OutputAppend
                    } else {
                        ShellRedirectionKind::OutputTruncate
                    },
                    source_fd: None,
                    static_path: static_word_value(&target).map(str::to_owned),
                    target,
                    span: self.redirection_span(target_span),
                })
            }
        }
    }

    fn redirection_span(&self, target: ShellSourceSpan) -> ShellSourceSpan {
        let mut start = target.start as usize;
        let bytes = self.request.source.as_bytes();
        while start > 0 && bytes[start - 1].is_ascii_whitespace() {
            start -= 1;
        }
        while start > 0 && matches!(bytes[start - 1], b'<' | b'>' | b'&' | b'|' | b'0'..=b'9') {
            start -= 1;
        }
        ShellSourceSpan::new(u32::try_from(start).unwrap_or(0), target.end)
    }

    fn mark_unsupported(&mut self, construct: &str, span: Option<&SourceSpan>) {
        let reason = ShellIncompleteReason::UnsupportedConstruct {
            construct: construct.to_owned(),
            span: span.and_then(|span| self.owned_span(span).ok()),
        };
        if !self.incomplete.contains(&reason) {
            self.incomplete.push(reason);
        }
    }

    fn owned_span(&self, span: &SourceSpan) -> Result<ShellSourceSpan, ShellAnalysisError> {
        self.owned_bounds((span.start.index, span.end.index))
    }

    fn owned_bounds(
        &self,
        (start, end): (usize, usize),
    ) -> Result<ShellSourceSpan, ShellAnalysisError> {
        let start = *self.char_to_byte.get(start).ok_or_else(|| {
            error(
                self.request.dialect,
                ShellAnalysisErrorKind::Parser,
                "parser source span starts outside input".to_owned(),
            )
        })?;
        let end = *self.char_to_byte.get(end).ok_or_else(|| {
            error(
                self.request.dialect,
                ShellAnalysisErrorKind::Parser,
                "parser source span ends outside input".to_owned(),
            )
        })?;
        Ok(ShellSourceSpan::new(
            u32::try_from(start).map_err(|_| {
                error(
                    self.request.dialect,
                    ShellAnalysisErrorKind::Parser,
                    "source span exceeds contract range".to_owned(),
                )
            })?,
            u32::try_from(end).map_err(|_| {
                error(
                    self.request.dialect,
                    ShellAnalysisErrorKind::Parser,
                    "source span exceeds contract range".to_owned(),
                )
            })?,
        ))
    }

    fn source_slice(&self, span: ShellSourceSpan) -> Result<&str, ShellAnalysisError> {
        self.request
            .source
            .get(span.start as usize..span.end as usize)
            .ok_or_else(|| {
                error(
                    self.request.dialect,
                    ShellAnalysisErrorKind::Parser,
                    "parser source span is not a valid UTF-8 boundary".to_owned(),
                )
            })
    }
}

fn command_match_candidates(
    source: &str,
    executable: &ShellWord,
    arguments: &[ShellWord],
    assignments: &[ShellAssignment],
) -> Vec<ShellCommandMatchCandidate> {
    let mut candidates = vec![ShellCommandMatchCandidate {
        subject: source.to_owned(),
        kind: ShellCommandMatchCandidateKind::Original,
        transformation: None,
    }];
    let Some(executable) = static_word_value(executable) else {
        return candidates;
    };
    // An assignment prefix can change execution semantics; do not silently drop it.
    if !assignments.is_empty() {
        return candidates;
    }
    let Some(arguments) = arguments
        .iter()
        .map(static_word_value)
        .collect::<Option<Vec<_>>>()
    else {
        return candidates;
    };
    // Joining words containing whitespace (or empty words) would lose their boundaries.
    if std::iter::once(executable)
        .chain(arguments.iter().copied())
        .any(|word| word.is_empty() || word.chars().any(char::is_whitespace))
    {
        return candidates;
    }
    let canonical = std::iter::once(executable)
        .chain(arguments)
        .collect::<Vec<_>>()
        .join(" ");
    if canonical != source {
        candidates.push(ShellCommandMatchCandidate {
            subject: canonical,
            kind: ShellCommandMatchCandidateKind::Canonical,
            transformation: Some("normalized static shell words".to_owned()),
        });
    }
    candidates
}

fn static_word_value(word: &ShellWord) -> Option<&str> {
    match word {
        ShellWord::Static { value, .. } => Some(value),
        ShellWord::Dynamic { .. } => None,
    }
}

fn file_redirection_kind(
    kind: &ast::IoFileRedirectKind,
    target: Option<&str>,
) -> ShellRedirectionKind {
    match kind {
        ast::IoFileRedirectKind::Read => ShellRedirectionKind::Input,
        ast::IoFileRedirectKind::Write | ast::IoFileRedirectKind::Clobber => {
            ShellRedirectionKind::OutputTruncate
        }
        ast::IoFileRedirectKind::Append => ShellRedirectionKind::OutputAppend,
        ast::IoFileRedirectKind::ReadAndWrite => ShellRedirectionKind::InputOutput,
        // `>&word` writes the file `word` unless the word names a descriptor.
        ast::IoFileRedirectKind::DuplicateOutput
            if target.is_some_and(|word| !is_descriptor(word)) =>
        {
            ShellRedirectionKind::OutputTruncate
        }
        ast::IoFileRedirectKind::DuplicateInput | ast::IoFileRedirectKind::DuplicateOutput => {
            ShellRedirectionKind::Duplicate
        }
    }
}

/// Whether the word after `>&` names a descriptor: digits, a closing `-`, or both.
fn is_descriptor(word: &str) -> bool {
    let digits = word.strip_suffix('-').unwrap_or(word);
    !word.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
}

fn owned_fd(fd: Option<i32>) -> Option<ShellFileDescriptor> {
    fd.and_then(|fd| u16::try_from(fd).ok())
        .map(ShellFileDescriptor)
}

fn extend_bounds(bounds: &mut Option<(usize, usize)>, span: Option<&SourceSpan>) {
    if let Some(span) = span {
        match bounds {
            Some((start, end)) => {
                *start = (*start).min(span.start.index);
                *end = (*end).max(span.end.index);
            }
            None => *bounds = Some((span.start.index, span.end.index)),
        }
    }
}

fn extend_owned_bounds(
    bounds: &mut Option<(usize, usize)>,
    span: ShellSourceSpan,
    char_to_byte: &[usize],
) {
    let start = char_to_byte.partition_point(|byte| *byte < span.start as usize);
    let end = char_to_byte.partition_point(|byte| *byte < span.end as usize);
    match bounds {
        Some((current_start, current_end)) => {
            *current_start = (*current_start).min(start);
            *current_end = (*current_end).max(end);
        }
        None => *bounds = Some((start, end)),
    }
}

fn collect_expansions(pieces: &[WordPieceWithSource], expansions: &mut Vec<ShellExpansionKind>) {
    for piece in pieces {
        match &piece.piece {
            WordPiece::Text(_) | WordPiece::SingleQuotedText(_) | WordPiece::EscapeSequence(_) => {}
            WordPiece::AnsiCQuotedText(text) => {
                if literal::ansi_c(text).is_none() {
                    expansions.push(ShellExpansionKind::Unsupported);
                }
            }
            WordPiece::DoubleQuotedSequence(nested)
            | WordPiece::GettextDoubleQuotedSequence(nested) => {
                collect_expansions(nested, expansions);
            }
            WordPiece::TildeExpansion(_) => expansions.push(ShellExpansionKind::Tilde),
            WordPiece::ParameterExpansion(_) => expansions.push(ShellExpansionKind::Parameter),
            WordPiece::CommandSubstitution(_) | WordPiece::BackquotedCommandSubstitution(_) => {
                expansions.push(ShellExpansionKind::Command);
            }
            WordPiece::ArithmeticExpression(_) => expansions.push(ShellExpansionKind::Arithmetic),
        }
    }
}

fn assignment_name(name: &ast::AssignmentName) -> String {
    match name {
        ast::AssignmentName::VariableName(name) => name.clone(),
        ast::AssignmentName::ArrayElementName(name, key) => format!("{name}[{key}]"),
    }
}

/// The process substitution that a redirection reads or writes, as `< <(command)`.
const fn process_target(redirect: &ast::IoRedirect) -> Option<&ast::SubshellCommand> {
    match redirect {
        ast::IoRedirect::File(_, _, ast::IoFileRedirectTarget::ProcessSubstitution(_, command)) => {
            Some(command)
        }
        _ => None,
    }
}

/// Whether a redirection hands text of the program to a command.
const fn is_text_input(redirect: &ast::IoRedirect) -> bool {
    matches!(
        redirect,
        ast::IoRedirect::HereDocument(..) | ast::IoRedirect::HereString(..)
    )
}

/// Whether a redirection of a command hands text of the program to it.
fn has_text_input(command: &ast::SimpleCommand) -> bool {
    command
        .prefix
        .iter()
        .flat_map(|prefix| &prefix.0)
        .chain(command.suffix.iter().flat_map(|suffix| &suffix.0))
        .any(|item| {
            matches!(item, ast::CommandPrefixOrSuffixItem::IoRedirect(redirect) if is_text_input(redirect))
        })
}

/// The word that a program receives for `<(command)`: the path of a file for its output.
fn process_path() -> ShellArgumentShape {
    ShellArgumentShape::One {
        prefix: "/".to_owned(),
        suffix: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_shell_command_analysis_models::{
        ShellAnalysisLimitKind, ShellAnalysisLimits, ShellAnalysisRequest,
    };

    #[test]
    fn rejects_unknown_schema_before_parsing() {
        let mut request = ShellAnalysisRequest::posix("true");
        request.schema_version += 1;
        assert_eq!(
            analyze(&request).unwrap_err().kind,
            ShellAnalysisErrorKind::UnsupportedSchema
        );
    }

    #[test]
    fn rejects_oversized_source_before_parsing() {
        let request = ShellAnalysisRequest {
            schema_version: SHELL_ANALYSIS_SCHEMA_VERSION,
            source: "true".to_owned(),
            dialect: ShellDialect::Posix,
            limits: ShellAnalysisLimits {
                max_source_bytes: 3,
                ..ShellAnalysisLimits::default()
            },
        };
        assert_eq!(
            analyze(&request).unwrap_err().kind,
            ShellAnalysisErrorKind::SourceLimitExceeded
        );
    }

    #[test]
    fn extracts_real_boundaries_but_not_quoted_separators() {
        let analysis = analyze(&ShellAnalysisRequest::posix(
            "rg 'foo|bar' .\nprintf '%s; %s' a b & rm generated",
        ))
        .unwrap();
        assert_eq!(analysis.commands.len(), 3);
        assert_eq!(analysis.commands[0].source, "rg 'foo|bar' .");
        assert_eq!(analysis.commands[1].source, "printf '%s; %s' a b");
        assert!(analysis.commands[1].context.background);
        assert_eq!(analysis.commands[2].source, "rm generated");
        assert!(analysis.completeness.is_complete());
    }

    #[test]
    fn traverses_control_flow_and_substitutions() {
        let analysis = analyze(&ShellAnalysisRequest::posix(
            "if test -f x; then printf '%s' \"$(cat x)\"; fi",
        ))
        .unwrap();
        assert_eq!(analysis.commands.len(), 3);
        assert_eq!(analysis.commands[0].source, "test -f x");
        assert_eq!(analysis.commands[1].source, "printf '%s' \"$(cat x)\"");
        assert_eq!(analysis.commands[2].source, "cat x");
        assert_eq!(
            analysis.commands[2].relation,
            ShellCommandRelation::CommandSubstitution
        );
    }

    #[test]
    fn extracts_redirections_without_heredoc_body_commands() {
        let analysis = analyze(&ShellAnalysisRequest::posix(
            "cat < input.txt\nprintf ok > output.txt\npython3 - <<'PY'\nrm -rf /\nPY\n",
        ))
        .unwrap();
        assert_eq!(analysis.commands.len(), 3);
        assert_eq!(analysis.redirections.len(), 3);
        assert_eq!(
            analysis.redirections[0].static_path.as_deref(),
            Some("input.txt")
        );
        assert_eq!(
            analysis.redirections[1].static_path.as_deref(),
            Some("output.txt")
        );
        assert_eq!(
            analysis.redirections[2].kind,
            ShellRedirectionKind::HereDocument
        );
    }

    #[test]
    fn traverses_every_posix_control_flow_branch() {
        for (source, expected) in [
            ("{ printf brace; }", vec!["printf brace"]),
            ("(printf subshell)", vec!["printf subshell"]),
            ("for item in a; do printf loop; done", vec!["printf loop"]),
            ("case x in x) printf case;; esac", vec!["printf case"]),
            (
                "while test -f x; do printf while; done",
                vec!["test -f x", "printf while"],
            ),
            (
                "until test -f x; do printf until; done",
                vec!["test -f x", "printf until"],
            ),
            (
                "if true; then printf then; elif false; then printf elif; else printf else; fi",
                vec!["true", "printf then", "false", "printf elif", "printf else"],
            ),
        ] {
            let analysis = analyze(&ShellAnalysisRequest::posix(source)).unwrap();
            assert_eq!(
                analysis
                    .commands
                    .iter()
                    .map(|command| command.source.as_str())
                    .collect::<Vec<_>>(),
                expected,
                "{source}"
            );
            assert!(analysis.completeness.is_complete(), "{source}");
        }
    }

    #[test]
    fn converts_every_file_redirection_kind() {
        for (source, expected) in [
            ("cat < input", ShellRedirectionKind::Input),
            ("printf x > output", ShellRedirectionKind::OutputTruncate),
            ("printf x >| output", ShellRedirectionKind::OutputTruncate),
            ("printf x >> output", ShellRedirectionKind::OutputAppend),
            ("cat <> data", ShellRedirectionKind::InputOutput),
            ("cat 0<&1", ShellRedirectionKind::Duplicate),
            ("printf x 1>&2", ShellRedirectionKind::Duplicate),
        ] {
            let analysis = analyze(&ShellAnalysisRequest::posix(source)).unwrap();
            assert_eq!(analysis.redirections[0].kind, expected, "{source}");
        }
    }

    #[test]
    fn enforces_each_analysis_limit() {
        let cases = [
            (
                ShellAnalysisLimits {
                    max_source_bytes: 1,
                    ..ShellAnalysisLimits::default()
                },
                ShellAnalysisLimitKind::SourceBytes,
            ),
            (
                ShellAnalysisLimits {
                    max_nodes: 1,
                    ..ShellAnalysisLimits::default()
                },
                ShellAnalysisLimitKind::Nodes,
            ),
            (
                ShellAnalysisLimits {
                    max_nesting_depth: 0,
                    ..ShellAnalysisLimits::default()
                },
                ShellAnalysisLimitKind::NestingDepth,
            ),
            (
                ShellAnalysisLimits {
                    max_commands: 1,
                    ..ShellAnalysisLimits::default()
                },
                ShellAnalysisLimitKind::Commands,
            ),
            (
                ShellAnalysisLimits {
                    max_redirections: 0,
                    ..ShellAnalysisLimits::default()
                },
                ShellAnalysisLimitKind::Redirections,
            ),
        ];
        for (limits, kind) in cases {
            let request = ShellAnalysisRequest {
                schema_version: SHELL_ANALYSIS_SCHEMA_VERSION,
                source: "printf a; printf b > output".to_owned(),
                dialect: ShellDialect::Posix,
                limits,
            };
            match analyze(&request) {
                Err(error) if kind == ShellAnalysisLimitKind::SourceBytes => {
                    assert_eq!(error.kind, ShellAnalysisErrorKind::SourceLimitExceeded);
                }
                Ok(analysis) => assert!(
                    matches!(
                        analysis.completeness,
                        ShellAnalysisCompleteness::Incomplete { ref reasons }
                            if reasons.iter().any(|reason| matches!(reason, ShellIncompleteReason::LimitExceeded { limit, .. } if *limit == kind))
                    ),
                    "missing {kind:?} result: {analysis:?}"
                ),
                result => panic!("unexpected limit result for {kind:?}: {result:?}"),
            }
        }
    }

    #[test]
    fn canonical_candidates_normalize_only_unambiguous_static_words() {
        for (source, canonical) in [
            ("git 'stash' pop", "git stash pop"),
            ("docker \"run\" image", "docker run image"),
            ("git\tstatus", "git status"),
            ("git --no-pager 'diff' --stat", "git --no-pager diff --stat"),
        ] {
            let analysis = analyze(&ShellAnalysisRequest::posix(source)).unwrap();
            assert_eq!(analysis.commands[0].match_candidates[0].subject, source);
            assert_eq!(analysis.commands[0].match_candidates[1].subject, canonical);
        }
        for source in [
            "git --no-pager diff --stat",
            "git -C elsewhere diff",
            "PATH=/tmp git 'stash'",
            "git 'stash pop'",
            "git '' stash",
            "git \"$subcommand\"",
        ] {
            let analysis = analyze(&ShellAnalysisRequest::posix(source)).unwrap();
            assert_eq!(
                analysis.commands[0].match_candidates.len(),
                1,
                "unsafe canonicalization for {source}"
            );
        }
    }

    #[test]
    fn parser_owned_argument_shapes_preserve_quote_boundaries() {
        let paths = |prefix: &str| ShellArgumentShape::Paths {
            prefix: prefix.to_owned(),
        };
        let one = |prefix: &str, suffix: &str| ShellArgumentShape::One {
            prefix: prefix.to_owned(),
            suffix: suffix.to_owned(),
        };
        for (source, expected) in [
            (
                "cmd \"$value\"",
                ShellArgumentShape::One {
                    prefix: String::new(),
                    suffix: String::new(),
                },
            ),
            (
                "cmd \"prefix-$value-suffix\"",
                ShellArgumentShape::One {
                    prefix: "prefix-".to_owned(),
                    suffix: "-suffix".to_owned(),
                },
            ),
            (
                "cmd \"a${x}b${y}c\"",
                ShellArgumentShape::One {
                    prefix: "a".to_owned(),
                    suffix: "c".to_owned(),
                },
            ),
            ("cmd $value", ShellArgumentShape::Many),
            ("cmd \"$@\"", ShellArgumentShape::Many),
            ("cmd *.rs", ShellArgumentShape::Many),
            ("cmd {add,x}*", ShellArgumentShape::Many),
            ("cmd ~/a*", ShellArgumentShape::Many),
            ("cmd ~/a", one("", "/a")),
            ("cmd ~user/a", one("", "/a")),
            ("cmd ~/a\"$x\"b", one("", "b")),
            ("cmd ~/$x", ShellArgumentShape::Many),
            ("cmd ~/{a,b}", ShellArgumentShape::Many),
            ("cmd ~+/a", one("", "/a")),
            ("cmd ~", ShellArgumentShape::Many),
            ("cmd ~/", ShellArgumentShape::Many),
            ("cmd ~/./", ShellArgumentShape::Many),
            ("cmd ~/\"$x\"", ShellArgumentShape::Many),
            ("cmd $dir/a*", ShellArgumentShape::Many),
            ("cmd a*$name", ShellArgumentShape::Many),
            ("cmd src/a*.rs", paths("src/a")),
            ("cmd src/{a,b}*", paths("src/")),
            ("cmd src/{a,b}", paths("src/")),
            ("cmd src/a{1..3}\"$x\"", ShellArgumentShape::Many),
            ("cmd {a,b}", ShellArgumentShape::Many),
            ("cmd \"${list[@]}\"", ShellArgumentShape::Many),
            ("cmd \"${x-$@}\"", ShellArgumentShape::Many),
            ("cmd \"${!name}\"", ShellArgumentShape::Many),
            ("cmd ${x:0:1}", ShellArgumentShape::Many),
            ("cmd <(ls)", one("/", "")),
            ("cmd a$((x + 1))b", one("a", "b")),
            ("cmd $#", one("", "")),
            ("cmd \"a${x:0:7}b\"", one("a", "b")),
            ("cmd \"${x//a/b}\"", one("", "")),
            ("cmd \"${x-y z}\"", one("", "")),
            ("cmd list=(a b)", one("list=(", "")),
            ("cmd 'my dir'/\"b c\"/a?", paths("my dir/b c/a")),
            ("cmd a\\*b*", paths("a*b")),
        ] {
            let analysis = analyze(&ShellAnalysisRequest::posix(source)).unwrap();
            // The commands of a process substitution come before the command that reads it.
            let command = analysis.commands.last().unwrap();
            let ShellWord::Dynamic { shape, .. } = &command.arguments[0] else {
                panic!("dynamic shape: {source}")
            };
            assert_eq!(shape, &expected, "{source}");
        }
        let analysis = analyze(&ShellAnalysisRequest::posix("cmd \"*.rs\" '*.txt'")).unwrap();
        assert!(
            analysis.commands[0]
                .arguments
                .iter()
                .all(|word| matches!(word, ShellWord::Static { .. }))
        );
    }

    #[test]
    fn nested_parameter_operands_are_traversed_without_expansion() {
        let analysis = analyze(&ShellAnalysisRequest::posix(
            "printf \"${x:-${y:-$(dangerous)}}\"",
        ))
        .unwrap();
        assert!(
            analysis
                .commands
                .iter()
                .any(|command| static_word_value(&command.executable) == Some("dangerous"))
        );
        let mut old = ShellAnalysisRequest::posix("exit 0");
        old.schema_version = 1;
        assert_eq!(
            analyze(&old).unwrap_err().kind,
            ShellAnalysisErrorKind::UnsupportedSchema
        );
    }

    #[test]
    fn dynamic_executable_and_eval_are_incomplete() {
        for source in ["cmd=printf; \"$cmd\" ok", "eval \"$SCRIPT\""] {
            let analysis = analyze(&ShellAnalysisRequest::posix(source)).unwrap();
            assert!(!analysis.completeness.is_complete());
        }
    }
}
