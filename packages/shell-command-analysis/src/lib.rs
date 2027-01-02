#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Bounded shell command analysis behind Bcode-owned contracts.

mod argument_shape;
mod builtins;
mod definite_env;
mod expansions;
mod literal;
mod nested_shell;
mod nesting;
mod variables;
mod word_pieces;

pub use definite_env::{DynamicTargetInfo, FolderBase, KnownRedirectionFolder, StaticShellFile};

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
    let (analysis, _) = analyze_with_targets(request, false)?;
    Ok(analysis)
}

/// Inspect parser-owned dynamic redirection folders and static sourced/stdin shell files for
/// `source`, using the same bounded parser and variable analysis as [`analyze`].
///
/// Performs no filesystem or environment I/O.
///
/// # Errors
///
/// Returns the same analysis errors as [`analyze`].
pub fn inspect_dynamic_targets(
    request: &bcode_shell_command_analysis_models::ShellAnalysisRequest,
) -> Result<DynamicTargetInfo, ShellAnalysisError> {
    let (_, targets) = analyze_with_targets(request, false)?;
    Ok(targets)
}

/// Analyze a POSIX `sh` script (such as one passed via `sh < file.sh`), using `sh` parser mode.
///
/// # Errors
///
/// Returns the same analysis errors as [`analyze`].
pub fn analyze_sh(
    request: &bcode_shell_command_analysis_models::ShellAnalysisRequest,
) -> Result<(ShellAnalysis, DynamicTargetInfo), ShellAnalysisError> {
    analyze_with_targets(request, true)
}

fn analyze_with_targets(
    request: &bcode_shell_command_analysis_models::ShellAnalysisRequest,
    posix_sh: bool,
) -> Result<(ShellAnalysis, DynamicTargetInfo), ShellAnalysisError> {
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

    let options = parser_options(posix_sh);
    let program = parse(request.dialect, &request.source, &options)?;
    // The first walk collects what the program puts into its variables, for the second one.
    let trusted = Variables::trusted();
    let mut collector = Adapter::new(request, options.clone(), &trusted);
    collector.program(&program)?;
    let mut known = collector.variables;
    let cwd_may_change = collector.flags.cwd_may_change;
    loop {
        let mut adapter = Adapter::new(request, options.clone(), &known);
        adapter.flags.cwd_may_change = cwd_may_change;
        adapter.program(&program)?;
        let found = std::mem::take(&mut adapter.variables);
        if !found.has_more_unknown(&known) {
            if adapter.evaluates_values && adapter.evaluable_text.runs_commands() {
                adapter.mark_unsupported("substitution_in_subscript_text", None);
            }
            if adapter.shell_input.can_be_script() {
                adapter.mark_unsupported("script_from_outer_input", None);
            }
            let targets = std::mem::take(&mut adapter.dynamic_targets);
            return Ok((adapter.finish(), targets));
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

/// Walk flags tracked alongside `DefiniteEnv` during AST traversal.
#[derive(Default)]
#[allow(clippy::struct_excessive_bools)]
struct WalkFlags {
    /// Whether any defined function could assign an unknown variable name.
    function_unknown: bool,
    /// Whether only pure preamble commands without command substitutions or output redirections
    /// have run so far.
    preamble_pure: bool,
    /// Whether `cd`, `pushd`, or `popd` appears anywhere in the program.
    cwd_may_change: bool,
    /// Whether an earlier command in the program could have created a symlink before the current
    /// statement's redirections open.
    may_create_symlink: bool,
}

struct Adapter<'a> {
    request: &'a bcode_shell_command_analysis_models::ShellAnalysisRequest,
    options: ParserOptions,
    /// What the whole program puts into its variables, also in the adapter of a nested script.
    known: &'a Variables,
    /// The variables that this walk found to be set.
    variables: Variables,
    /// Definite static values of variables set along the current control-flow path.
    definite: definite_env::DefiniteEnv,
    /// Variable most recently assigned directly by `var=$(mktemp ...)` in the immediately preceding
    /// pipeline/condition, eligible for non-empty promotion on success (`&&`, `|| exit`, `if ... then`).
    last_mktemp_var: Option<String>,
    /// Variables assigned by any function defined so far.
    function_assigned: BTreeSet<String>,
    flags: WalkFlags,
    /// Source span of the simple command currently being analyzed.
    current_command_span: Option<ShellSourceSpan>,
    /// Active `env -C`/`--chdir` directory when analyzing an inline nested shell script (`-c`,
    /// piped, here-doc, or process substitution).
    active_chdir: Option<nested_shell::EnvChdir>,
    /// Parser-owned dynamic target facts collected during traversal.
    dynamic_targets: DynamicTargetInfo,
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
            definite: definite_env::DefiniteEnv::default(),
            last_mktemp_var: None,
            function_assigned: BTreeSet::new(),
            flags: WalkFlags {
                function_unknown: false,
                preamble_pure: true,
                cwd_may_change: false,
                may_create_symlink: false,
            },
            current_command_span: None,
            active_chdir: None,
            dynamic_targets: DynamicTargetInfo::default(),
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
            if item_context.background {
                let saved = self.definite.clone();
                self.and_or_list(and_or, item_context, depth.saturating_add(1))?;
                // Backgrounded commands run in a subshell; their assignments do not escape.
                self.definite = saved;
                self.flags.preamble_pure = false;
            } else {
                self.and_or_list(and_or, item_context, depth.saturating_add(1))?;
            }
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
        let mut pipeline_context = context;
        pipeline_context.conditional |= conditional;
        self.last_mktemp_var = None;
        self.pipeline(&list.first, pipeline_context, depth.saturating_add(1))?;
        if !conditional {
            return Ok(());
        }
        let mut merged = self.definite.clone();
        let mut saw_or = false;
        let first_mktemp = self.last_mktemp_var.clone();
        for (index, item) in list.additional.iter().enumerate() {
            let (is_or, pipeline) = match item {
                ast::AndOr::And(pipeline) => (false, pipeline),
                ast::AndOr::Or(pipeline) => (true, pipeline),
            };
            if is_or {
                saw_or = true;
            }
            // After any `||`, or entering a `||` branch, earlier pipelines may have been skipped,
            // so the environment entering this pipeline must be the join of all paths so far.
            if is_or || saw_or {
                self.definite = merged.clone();
            } else if let Some(var) = self.last_mktemp_var.as_deref() {
                // `var=$(mktemp ...) && ...`: the right-hand pipeline runs only if `mktemp` exited 0.
                self.definite.mark_mktemp_non_empty(var);
            }
            self.last_mktemp_var = None;
            self.pipeline(pipeline, pipeline_context, depth.saturating_add(1))?;
            if index == 0
                && is_or
                && self.pipeline_always_exits(pipeline)
                && let Some(var) = first_mktemp.as_deref()
            {
                // `var=$(mktemp ...) || exit [N]`: the immediately following `||` branch exits
                // unconditionally on failure, so execution continues only when `mktemp` succeeded.
                merged.mark_mktemp_non_empty(var);
            } else {
                merged.join(&self.definite);
            }
        }
        self.definite = merged;
        self.last_mktemp_var = None;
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
        let is_multi = pipeline.seq.len() > 1;
        let saved_env = is_multi.then(|| self.definite.clone());
        if is_multi {
            self.flags.preamble_pure = false;
        }
        for (index, command) in pipeline.seq.iter().enumerate() {
            if let Some(saved) = &saved_env {
                self.definite = saved.clone();
            }
            let piped_input = if index > 0 {
                let prev = &pipeline.seq[index - 1];
                Some(self.produced_script(prev)?.map_or(
                    expansions::PipedInput::Unknown,
                    expansions::PipedInput::Known,
                ))
            } else {
                None
            };
            let mut command_context = context;
            command_context.conditional |= is_multi;
            let was_read = std::mem::take(&mut self.shell_input.is_read);
            self.command(
                command,
                command_context,
                is_multi.then_some(ShellPipelinePosition {
                    index: u16::try_from(index).unwrap_or(u16::MAX),
                    count,
                    negated: pipeline.bang,
                }),
                piped_input.as_ref(),
                depth.saturating_add(1),
            )?;
            // A shell inside a compound command receiving piped input (e.g. `echo ... | { sh; }`)
            // reads that piped input as a script.
            if piped_input.is_some() && self.shell_input.is_read {
                self.shell_input.of_group = true;
            }
            self.shell_input.is_read |= was_read;
        }
        if let Some(saved) = saved_env {
            self.definite = saved;
        }
        if pipeline.bang || is_multi {
            self.last_mktemp_var = None;
        }
        Ok(())
    }

    fn command(
        &mut self,
        command: &ast::Command,
        context: WalkContext,
        pipeline: Option<ShellPipelinePosition>,
        piped_input: Option<&expansions::PipedInput>,
        depth: u16,
    ) -> Result<(), ShellAnalysisError> {
        self.visit_node(depth);
        if self.should_stop(depth) {
            return Ok(());
        }
        match command {
            ast::Command::Simple(simple) => {
                self.simple_command(simple, context, pipeline, piped_input, depth)
            }
            ast::Command::Compound(compound, redirects) => {
                self.compound_command(compound, context, depth.saturating_add(1))?;
                if let Some(redirects) = redirects {
                    self.redirections_of_group(redirects, context, depth)?;
                }
                Ok(())
            }
            ast::Command::Function(function) => {
                self.function_name(function);
                // Record assignments inside the function body so later calls kill them.
                match &function.body.0 {
                    ast::CompoundCommand::BraceGroup(group) => {
                        definite_env::collect_assigned_in_list(
                            &group.list,
                            None,
                            &mut self.function_assigned,
                            &mut self.flags.function_unknown,
                        );
                    }
                    ast::CompoundCommand::Subshell(group) => {
                        definite_env::collect_assigned_in_list(
                            &group.list,
                            None,
                            &mut self.function_assigned,
                            &mut self.flags.function_unknown,
                        );
                    }
                    _ => self.flags.function_unknown = true,
                }
                let saved = std::mem::take(&mut self.definite);
                let saved_preamble = self.flags.preamble_pure;
                self.flags.preamble_pure = false;
                self.compound_command(&function.body.0, context, depth.saturating_add(1))?;
                if let Some(redirects) = &function.body.1 {
                    self.redirections_of_group(redirects, context, depth)?;
                }
                self.definite = saved;
                self.flags.preamble_pure = saved_preamble;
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

    #[allow(clippy::too_many_lines)]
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
                    self.definite.kill_all();
                } else {
                    // With space between two of the parentheses, they are subshells.
                    let commands = source[1..source.len() - 1].to_owned();
                    let relation = ShellCommandRelation::Nested;
                    let options = self.options.clone();
                    let saved = self.definite.clone();
                    self.flags.preamble_pure = false;
                    self.script(commands, options, relation, None, context, depth)?;
                    self.definite = saved;
                }
            }
            ast::CompoundCommand::ArithmeticForClause(command) => {
                self.flags.preamble_pure = false;
                self.definite.kill_all();
                for expression in [&command.initializer, &command.condition, &command.updater]
                    .into_iter()
                    .flatten()
                {
                    self.arithmetic(&expression.value, None, context, depth)?;
                }
                context.relation = ShellCommandRelation::Nested;
                context.loop_depth = context.loop_depth.saturating_add(1);
                self.compound_list(&command.body.list, context, depth)?;
                self.definite.kill_all();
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
                let saved = self.definite.clone();
                self.flags.preamble_pure = false;
                context.relation = ShellCommandRelation::Nested;
                self.compound_list(&command.list, context, depth)?;
                self.definite = saved;
            }
            ast::CompoundCommand::ForClause(command) => {
                self.flags.preamble_pure = false;
                self.loop_values(command)?;
                for value in command.values.iter().flatten() {
                    self.expansions(&value.value, false, None, context, depth)?;
                }
                // Resolve static loop items before killing loop-body mutations.
                let mut resolved_items = BTreeSet::new();
                let mut all_items_static = command.values.is_some();
                if let Some(values) = &command.values {
                    for value in values {
                        let pieces = self.pieces(&value.value, false)?;
                        if let Some(expanded) =
                            self.definite
                                .resolve_word(&pieces, false, !self.known.splits)
                        {
                            resolved_items.extend(expanded);
                        } else {
                            all_items_static = false;
                            break;
                        }
                    }
                }
                let mut body_assigned = self.function_assigned.clone();
                let mut body_unknown = self.flags.function_unknown;
                let loop_hint =
                    all_items_static.then_some((command.variable_name.as_str(), &resolved_items));
                definite_env::collect_assigned_in_list(
                    &command.body.list,
                    loop_hint,
                    &mut body_assigned,
                    &mut body_unknown,
                );
                if body_unknown {
                    self.definite.kill_all();
                } else {
                    self.definite.kill_many(&body_assigned);
                }
                let saved_after_kill = self.definite.clone();
                if all_items_static
                    && !body_unknown
                    && !body_assigned.contains(&command.variable_name)
                {
                    self.definite
                        .set_values(&command.variable_name, resolved_items);
                } else {
                    self.definite.kill(&command.variable_name);
                }
                context.relation = ShellCommandRelation::Nested;
                context.loop_depth = context.loop_depth.saturating_add(1);
                self.compound_list(&command.body.list, context, depth)?;
                self.definite = saved_after_kill;
                self.definite.kill(&command.variable_name);
            }
            ast::CompoundCommand::CaseClause(command) => {
                self.expansions(&command.value.value, false, None, context, depth)?;
                let before = self.definite.clone();
                let mut merged = before.clone();
                context.relation = ShellCommandRelation::Nested;
                context.conditional = true;
                for item in &command.cases {
                    for pattern in &item.patterns {
                        self.expansions(&pattern.value, false, None, context, depth)?;
                    }
                    if let Some(list) = &item.cmd {
                        self.definite = before.clone();
                        self.compound_list(list, context, depth)?;
                        merged.join(&self.definite);
                    }
                }
                self.definite = merged;
            }
            ast::CompoundCommand::IfClause(command) => {
                context.relation = ShellCommandRelation::Nested;
                context.conditional = true;
                self.last_mktemp_var = None;
                self.compound_list(&command.condition, context, depth)?;
                let cond_mktemp = self.last_mktemp_var.take();
                let mut after_cond = self.definite.clone();
                let cond_preamble = self.flags.preamble_pure;
                if let Some(var) = cond_mktemp.as_deref() {
                    self.definite.mark_mktemp_non_empty(var);
                }
                self.compound_list(&command.then, context, depth)?;
                let mut merged = self.definite.clone();
                let mut has_else = false;
                if let Some(elses) = &command.elses {
                    for else_clause in elses {
                        self.definite = after_cond.clone();
                        self.flags.preamble_pure = cond_preamble;
                        if let Some(condition) = &else_clause.condition {
                            self.compound_list(condition, context, depth)?;
                            after_cond = self.definite.clone();
                        } else {
                            has_else = true;
                        }
                        self.compound_list(&else_clause.body, context, depth)?;
                        merged.join(&self.definite);
                    }
                }
                if !has_else {
                    merged.join(&after_cond);
                }
                self.definite = merged;
            }
            ast::CompoundCommand::WhileClause(command)
            | ast::CompoundCommand::UntilClause(command) => {
                self.flags.preamble_pure = false;
                let mut loop_assigned = self.function_assigned.clone();
                let mut loop_unknown = self.flags.function_unknown;
                definite_env::collect_assigned_in_list(
                    &command.0,
                    None,
                    &mut loop_assigned,
                    &mut loop_unknown,
                );
                definite_env::collect_assigned_in_list(
                    &command.1.list,
                    None,
                    &mut loop_assigned,
                    &mut loop_unknown,
                );
                if loop_unknown {
                    self.definite.kill_all();
                } else {
                    self.definite.kill_many(&loop_assigned);
                }
                let saved = self.definite.clone();
                context.relation = ShellCommandRelation::Nested;
                context.conditional = true;
                context.loop_depth = context.loop_depth.saturating_add(1);
                self.compound_list(&command.0, context, depth)?;
                self.compound_list(&command.1.list, context, depth)?;
                self.definite = saved;
            }
            ast::CompoundCommand::Coprocess(command) => {
                self.flags.preamble_pure = false;
                if let Some(name) = &command.name {
                    self.assign_unknown(&name.value);
                    self.definite.kill(&name.value);
                }
                let saved = self.definite.clone();
                context.relation = ShellCommandRelation::Nested;
                context.background = true;
                self.command(&command.body, context, None, None, depth)?;
                self.definite = saved;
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
            self.shell_input.of_group |=
                is_text_input(redirect) || is_stdin_script_redirect(redirect);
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

    #[allow(clippy::too_many_lines)]
    fn simple_command(
        &mut self,
        command: &ast::SimpleCommand,
        context: WalkContext,
        pipeline: Option<ShellPipelinePosition>,
        piped_input: Option<&expansions::PipedInput>,
        depth: u16,
    ) -> Result<(), ShellAnalysisError> {
        let Some(executable) = &command.word_or_name else {
            self.simple_items(command, None, depth)?;
            self.command_item_substitutions(command, None, context, depth)?;
            self.update_definite_from_standalone_assignments(command)?;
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
        let raw_executable_word = self.word(executable)?;
        let resolved_executables =
            self.resolve_executable_words(executable, raw_executable_word)?;
        let prev_cmd_span = self.current_command_span.replace(span);
        let command_context = ShellCommandContext {
            pipeline,
            conditional: context.conditional,
            background: context.background,
            loop_depth: context.loop_depth,
            substitution_depth: context.substitution_depth,
        };
        let mut any_cd = false;
        let mut all_pure_preamble = self.flags.preamble_pure
            && redirects.iter().all(|redirect| {
                matches!(
                    redirect.kind,
                    ShellRedirectionKind::Input
                        | ShellRedirectionKind::Duplicate
                        | ShellRedirectionKind::Close
                        | ShellRedirectionKind::HereDocument
                        | ShellRedirectionKind::HereString
                )
            })
            && !self.command_has_side_effect_words(command)?;
        for (variant_index, executable_word) in resolved_executables.into_iter().enumerate() {
            if variant_index > 0 && self.commands.len() >= self.request.limits.max_commands as usize
            {
                self.incomplete.push(ShellIncompleteReason::LimitExceeded {
                    limit: ShellAnalysisLimitKind::Commands,
                    maximum: self.request.limits.max_commands,
                });
                break;
            }
            let variant_id = ShellCommandId(u32::try_from(self.commands.len()).unwrap_or(u32::MAX));
            let mut variant_args = arguments.clone();
            self.resolve_launcher_target_argument(command, &executable_word, &mut variant_args)?;
            self.env_assignments(command, &executable_word, &mut variant_args)?;
            let exec_static = static_word_value(&executable_word).map(str::to_owned);
            self.assigning_builtin(command, executable, exec_static.as_deref())?;
            self.note_command(command, executable, &executable_word, &variant_args);
            if matches!(exec_static.as_deref(), Some("cd" | "pushd" | "popd")) {
                any_cd = true;
            }
            if matches!(exec_static.as_deref(), Some("source" | "."))
                && assignments.is_empty()
                && redirects.is_empty()
                && let Some(path_word) = source_file_argument(command)
            {
                let active_chdir = self.active_chdir.clone();
                self.record_static_shell_file(
                    executable,
                    path_word,
                    nested_shell::Language::Same,
                    true,
                    false,
                    active_chdir.as_ref(),
                    active_chdir.as_ref(),
                )?;
            }
            all_pure_preamble &= exec_static
                .as_deref()
                .is_some_and(|name| definite_env::is_pure_preamble_command(name, false, false));
            let match_candidates = command_match_candidates(
                &source,
                span,
                &executable_word,
                &variant_args,
                &assignments,
            );
            let nested_args = variant_args.clone();
            self.commands.push(ShellCommand {
                id: variant_id,
                parent_id: context.parent_id,
                relation: context.relation,
                span,
                source: source.clone(),
                executable: executable_word,
                arguments: variant_args,
                assignments: assignments.clone(),
                context: command_context,
                match_candidates,
            });
            let was_read = std::mem::take(&mut self.shell_input.is_read);
            self.nested_shell(
                command,
                executable,
                exec_static.as_deref(),
                &nested_args,
                variant_id,
                piped_input,
                context,
                depth,
            )?;
            // A shell in the script, or this one, reads the input by another way than as its script.
            self.shell_input.of_group |= self.shell_input.is_read && has_text_input(command);
            self.shell_input.is_read |= was_read;
            self.update_definite_from_command(command, exec_static.as_deref())?;
        }
        self.current_command_span = prev_cmd_span;
        self.flags.cwd_may_change |= any_cd;
        if !all_pure_preamble {
            self.flags.preamble_pure = false;
        }
        self.last_mktemp_var = None;
        if !self.command_is_symlink_safe(command) {
            self.flags.may_create_symlink = true;
        }
        self.redirections.extend(redirects);
        self.expansions(&executable.value, false, Some(id), context, depth)?;
        self.command_item_substitutions(command, Some(id), context, depth)?;
        Ok(())
    }

    /// Resolve a dynamic executable word via `self.definite` if every piece is definitely assigned
    /// to a bounded non-empty set of static strings by this command.
    fn resolve_executable_words(
        &self,
        executable: &ast::Word,
        raw: ShellWord,
    ) -> Result<Vec<ShellWord>, ShellAnalysisError> {
        let ShellWord::Dynamic { span, .. } = raw else {
            return Ok(vec![raw]);
        };
        let pieces = self.pieces(&executable.value, false)?;
        if let Some(values) = self
            .definite
            .resolve_word(&pieces, false, !self.known.splits)
            && values.iter().all(|value| !value.is_empty())
        {
            return Ok(values
                .into_iter()
                .map(|value| ShellWord::Static { value, span })
                .collect());
        }
        Ok(vec![raw])
    }

    /// When a launcher (`env`, `command`, `exec`, `builtin`, `time`) receives a target executable
    /// from a variable definitely set by this command (for example `BIN=git; env CI=1 "$BIN" status`),
    /// resolve that argument word to a static word.
    fn resolve_launcher_target_argument(
        &self,
        command: &ast::SimpleCommand,
        executable: &ShellWord,
        arguments: &mut [ShellWord],
    ) -> Result<(), ShellAnalysisError> {
        let Some(name) = static_word_value(executable).map(nested_shell::basename) else {
            return Ok(());
        };
        if !matches!(name, "env" | "command" | "exec" | "builtin" | "time") {
            return Ok(());
        }
        let words: Vec<Option<&ast::Word>> = command
            .suffix
            .iter()
            .flat_map(|suffix| &suffix.0)
            .filter_map(|item| match item {
                ast::CommandPrefixOrSuffixItem::Word(word)
                | ast::CommandPrefixOrSuffixItem::AssignmentWord(_, word) => Some(Some(word)),
                ast::CommandPrefixOrSuffixItem::ProcessSubstitution(_, _) => Some(None),
                ast::CommandPrefixOrSuffixItem::IoRedirect(_) => None,
            })
            .collect();
        let mut index = 0;
        let mut after_sep = false;
        while let Some(arg) = arguments.get(index) {
            match arg {
                ShellWord::Static { value, .. } => {
                    if !after_sep && value == "--" {
                        after_sep = true;
                        index += 1;
                        continue;
                    }
                    if !after_sep
                        && ((name == "env"
                            && matches!(value.as_str(), "-u" | "--unset" | "-C" | "--chdir"))
                            || (name == "exec" && value == "-a")
                            || (name == "time" && matches!(value.as_str(), "-f" | "-o")))
                    {
                        index += 2;
                        continue;
                    }
                    if !after_sep && value.starts_with('-') {
                        index += 1;
                        continue;
                    }
                    if name == "env" && !after_sep && value.contains('=') {
                        index += 1;
                        continue;
                    }
                    break;
                }
                ShellWord::Dynamic { span, .. } => {
                    let Some(Some(word)) = words.get(index) else {
                        break;
                    };
                    let pieces = self.pieces(&word.value, false)?;
                    if let Some(resolved) =
                        self.definite
                            .resolve_word(&pieces, false, !self.known.splits)
                        && let [single] = resolved.as_slice()
                        && !single.is_empty()
                        && (after_sep
                            || (!single.starts_with('-')
                                && (name != "env" || !single.contains('='))))
                    {
                        arguments[index] = ShellWord::Static {
                            value: single.clone(),
                            span: *span,
                        };
                    }
                    break;
                }
            }
        }
        Ok(())
    }

    fn command_has_side_effect_words(
        &self,
        command: &ast::SimpleCommand,
    ) -> Result<bool, ShellAnalysisError> {
        if let Some(exec) = &command.word_or_name
            && definite_env::word_has_side_effect(&self.pieces(&exec.value, false)?)
        {
            return Ok(true);
        }
        for item in command
            .prefix
            .iter()
            .flat_map(|prefix| &prefix.0)
            .chain(command.suffix.iter().flat_map(|suffix| &suffix.0))
        {
            match item {
                ast::CommandPrefixOrSuffixItem::Word(word) => {
                    if definite_env::word_has_side_effect(&self.pieces(&word.value, false)?) {
                        return Ok(true);
                    }
                }
                ast::CommandPrefixOrSuffixItem::AssignmentWord(assignment, _) => {
                    if let ast::AssignmentValue::Scalar(word) = &assignment.value
                        && definite_env::word_has_side_effect(&self.pieces(&word.value, false)?)
                    {
                        return Ok(true);
                    }
                }
                ast::CommandPrefixOrSuffixItem::ProcessSubstitution(_, _) => return Ok(true),
                ast::CommandPrefixOrSuffixItem::IoRedirect(_) => {}
            }
        }
        Ok(false)
    }

    fn update_definite_from_standalone_assignments(
        &mut self,
        command: &ast::SimpleCommand,
    ) -> Result<(), ShellAnalysisError> {
        for item in command
            .prefix
            .iter()
            .flat_map(|prefix| &prefix.0)
            .chain(command.suffix.iter().flat_map(|suffix| &suffix.0))
        {
            if let ast::CommandPrefixOrSuffixItem::IoRedirect(redirect) = item {
                if !matches!(
                    redirect,
                    ast::IoRedirect::HereDocument(..)
                        | ast::IoRedirect::HereString(..)
                        | ast::IoRedirect::File(
                            _,
                            ast::IoFileRedirectKind::Read | ast::IoFileRedirectKind::DuplicateInput,
                            _,
                        )
                ) {
                    self.flags.preamble_pure = false;
                }
                continue;
            }
            let ast::CommandPrefixOrSuffixItem::AssignmentWord(assignment, _) = item else {
                continue;
            };
            self.apply_definite_assignment(assignment)?;
        }
        Ok(())
    }

    fn apply_definite_assignment(
        &mut self,
        assignment: &ast::Assignment,
    ) -> Result<(), ShellAnalysisError> {
        match (&assignment.name, &assignment.value) {
            (ast::AssignmentName::VariableName(name), ast::AssignmentValue::Scalar(word)) => {
                let pieces = self.pieces(&word.value, false)?;
                if definite_env::word_has_side_effect(&pieces) {
                    self.flags.preamble_pure = false;
                }
                if !assignment.append
                    && let Some((mktemp_dir, is_dir)) =
                        definite_env::mktemp_directory(&pieces, self.request.dialect, &self.options)
                {
                    self.definite.set_mktemp(name, mktemp_dir, is_dir);
                    self.last_mktemp_var = Some(name.clone());
                    return Ok(());
                }
                self.last_mktemp_var = None;
                if let Some(resolved) =
                    self.definite
                        .resolve_word(&pieces, false, !self.known.splits)
                {
                    let vals: BTreeSet<String> = resolved.into_iter().collect();
                    if assignment.append {
                        self.definite.append_values(name, &vals);
                    } else {
                        self.definite.set_values(name, vals);
                    }
                } else {
                    self.definite.kill(name);
                }
            }
            (
                ast::AssignmentName::VariableName(name)
                | ast::AssignmentName::ArrayElementName(name, _),
                _,
            ) => {
                self.flags.preamble_pure = false;
                self.definite.kill(name);
            }
        }
        Ok(())
    }

    fn update_definite_from_command(
        &mut self,
        command: &ast::SimpleCommand,
        executable: Option<&str>,
    ) -> Result<(), ShellAnalysisError> {
        let Some(name) = executable else {
            self.definite.kill_all();
            return Ok(());
        };
        if self.shell_input.functions.contains(name) {
            if self.flags.function_unknown {
                self.definite.kill_all();
            } else {
                self.definite.kill_many(&self.function_assigned);
            }
        }
        match name {
            "export" | "readonly" | "local" | "declare" | "typeset" => {
                let mut can_apply_scalar = true;
                for item in command.suffix.iter().flat_map(|suffix| &suffix.0) {
                    match item {
                        ast::CommandPrefixOrSuffixItem::Word(word) => {
                            let pieces = self.pieces(&word.value, false)?;
                            let Some(val) = literal::value(&pieces, false) else {
                                self.definite.kill_all();
                                return Ok(());
                            };
                            if val == "--" {
                                continue;
                            }
                            if val.starts_with(['-', '+']) {
                                if val.contains(['i', 'a', 'A', 'n', 'f', 'F']) {
                                    can_apply_scalar = false;
                                }
                                continue;
                            }
                            // Bare variable name without `=`: leaves value unchanged (unless -i etc.).
                            if !can_apply_scalar {
                                self.definite.kill(&val);
                            }
                        }
                        ast::CommandPrefixOrSuffixItem::AssignmentWord(assignment, _) => {
                            if can_apply_scalar {
                                self.apply_definite_assignment(assignment)?;
                            } else {
                                let (ast::AssignmentName::VariableName(var)
                                | ast::AssignmentName::ArrayElementName(var, _)) = &assignment.name;
                                self.definite.kill(var);
                            }
                        }
                        ast::CommandPrefixOrSuffixItem::ProcessSubstitution(_, _) => {
                            self.definite.kill_all();
                            return Ok(());
                        }
                        ast::CommandPrefixOrSuffixItem::IoRedirect(_) => {}
                    }
                }
            }
            "unset" => {
                for item in command.suffix.iter().flat_map(|suffix| &suffix.0) {
                    if let ast::CommandPrefixOrSuffixItem::Word(word) = item {
                        let pieces = self.pieces(&word.value, false)?;
                        if let Some(val) = literal::value(&pieces, false) {
                            if !val.starts_with('-') {
                                self.definite.kill(&val);
                            }
                        } else {
                            self.definite.kill_all();
                            return Ok(());
                        }
                    }
                }
            }
            "eval" | "." | "source" | "read" | "mapfile" | "readarray" | "getopts" | "let" => {
                self.definite.kill_all();
            }
            "cd" | "pushd" | "popd" => {
                self.definite.kill("PWD");
                self.definite.kill("OLDPWD");
            }
            _ => {}
        }
        Ok(())
    }

    /// Whether a simple command cannot create symlinks (pure shell builtins without command
    /// substitutions).
    fn command_is_symlink_safe(&self, command: &ast::SimpleCommand) -> bool {
        if self.command_has_side_effect_words(command).unwrap_or(true) {
            return false;
        }
        let Some(exec) = &command.word_or_name else {
            return true;
        };
        let Ok(pieces) = self.pieces(&exec.value, false) else {
            return false;
        };
        let Some(name) = literal::value(&pieces, false) else {
            return false;
        };
        !self.shell_input.functions.contains(&name)
            && (matches!(
                name.as_str(),
                "test"
                    | "["
                    | ":"
                    | "true"
                    | "false"
                    | "echo"
                    | "printf"
                    | "export"
                    | "readonly"
                    | "local"
                    | "declare"
                    | "typeset"
                    | "unset"
                    | "exit"
                    | "return"
            ) || (name == "mktemp" && !self.known.is_assigned("PATH") && !self.known.any))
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
                    for entry in converted {
                        extend_owned_bounds(bounds, entry.span, &self.char_to_byte);
                        redirects.push(entry);
                    }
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
        self.redirections.extend(converted);
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn convert_redirection(
        &mut self,
        redirect: &ast::IoRedirect,
        command_id: Option<ShellCommandId>,
    ) -> Result<Vec<ShellRedirection>, ShellAnalysisError> {
        match redirect {
            ast::IoRedirect::File(fd, kind, target) => {
                let (target_word, static_paths, dynamic_word) = match target {
                    ast::IoFileRedirectTarget::Filename(word) => {
                        let owned = self.word(word)?;
                        if let Some(path) = static_word_value(&owned) {
                            (owned.clone(), vec![Some(path.to_owned())], None)
                        } else {
                            let pieces = self.pieces(&word.value, false)?;
                            if let Some(resolved) =
                                self.definite
                                    .resolve_word(&pieces, false, !self.known.splits)
                                && resolved.iter().all(|path| !path.is_empty())
                            {
                                (owned, resolved.into_iter().map(Some).collect(), None)
                            } else {
                                (owned, vec![None], Some(word))
                            }
                        }
                    }
                    ast::IoFileRedirectTarget::Duplicate(word) => {
                        let owned = self.word(word)?;
                        let path = static_word_value(&owned).map(str::to_owned);
                        (owned, vec![path], None)
                    }
                    ast::IoFileRedirectTarget::Fd(fd) => {
                        let value = fd.to_string();
                        (
                            ShellWord::Static {
                                value: value.clone(),
                                span: ShellSourceSpan::default(),
                            },
                            vec![Some(value)],
                            None,
                        )
                    }
                    // Its commands are visited in place of this; there is no file to judge.
                    ast::IoFileRedirectTarget::ProcessSubstitution(_, _) => (
                        ShellWord::Dynamic {
                            shape: process_path(),
                            expansions: vec![ShellExpansionKind::Process],
                            span: ShellSourceSpan::default(),
                        },
                        vec![None],
                        None,
                    ),
                };
                let target_span = target_word.span();
                let redirect_span = self.redirection_span(target_span);
                if let Some(word) = dynamic_word
                    && matches!(
                        file_redirection_kind(kind, None),
                        ShellRedirectionKind::Input
                            | ShellRedirectionKind::OutputTruncate
                            | ShellRedirectionKind::OutputAppend
                            | ShellRedirectionKind::InputOutput
                    )
                {
                    let pieces = self.pieces(&word.value, false)?;
                    if let Some(folder) = self.definite.resolve_known_folder(
                        &pieces,
                        self.known,
                        self.flags.cwd_may_change,
                        self.flags.may_create_symlink,
                        redirect_span,
                    ) {
                        self.dynamic_targets.known_redirection_folders.push(folder);
                    }
                }
                Ok(static_paths
                    .into_iter()
                    .map(|static_path| {
                        let resolved_kind = file_redirection_kind(kind, static_path.as_deref());
                        let static_path = match static_path {
                            Some(path)
                                if matches!(
                                    resolved_kind,
                                    ShellRedirectionKind::Input
                                        | ShellRedirectionKind::OutputTruncate
                                        | ShellRedirectionKind::OutputAppend
                                        | ShellRedirectionKind::InputOutput
                                ) =>
                            {
                                self.apply_active_chdir_to_path(path)
                            }
                            other => other,
                        };
                        ShellRedirection {
                            command_id,
                            kind: resolved_kind,
                            source_fd: owned_fd(*fd),
                            target: target_word.clone(),
                            static_path,
                            span: redirect_span,
                        }
                    })
                    .collect())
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
                Ok(vec![ShellRedirection {
                    command_id,
                    kind: ShellRedirectionKind::HereDocument,
                    source_fd: owned_fd(*fd),
                    static_path: static_word_value(&target).map(str::to_owned),
                    target,
                    span: self.redirection_span(target_span),
                }])
            }
            ast::IoRedirect::HereString(fd, word) => {
                let target = self.word(word)?;
                let target_span = target.span();
                Ok(vec![ShellRedirection {
                    command_id,
                    kind: ShellRedirectionKind::HereString,
                    source_fd: owned_fd(*fd),
                    static_path: None,
                    target,
                    span: self.redirection_span(target_span),
                }])
            }
            ast::IoRedirect::OutputAndError(word, append) => {
                let target = self.word(word)?;
                let target_span = target.span();
                let redirect_span = self.redirection_span(target_span);
                let kind = if *append {
                    ShellRedirectionKind::OutputAppend
                } else {
                    ShellRedirectionKind::OutputTruncate
                };
                if let Some(path) = static_word_value(&target) {
                    return Ok(vec![ShellRedirection {
                        command_id,
                        kind,
                        source_fd: None,
                        static_path: self.apply_active_chdir_to_path(path.to_owned()),
                        target,
                        span: redirect_span,
                    }]);
                }
                let pieces = self.pieces(&word.value, false)?;
                if let Some(resolved) =
                    self.definite
                        .resolve_word(&pieces, false, !self.known.splits)
                    && resolved.iter().all(|path| !path.is_empty())
                {
                    return Ok(resolved
                        .into_iter()
                        .map(|path| ShellRedirection {
                            command_id,
                            kind,
                            source_fd: None,
                            static_path: self.apply_active_chdir_to_path(path),
                            target: target.clone(),
                            span: redirect_span,
                        })
                        .collect());
                }
                if let Some(folder) = self.definite.resolve_known_folder(
                    &pieces,
                    self.known,
                    self.flags.cwd_may_change,
                    self.flags.may_create_symlink,
                    redirect_span,
                ) {
                    self.dynamic_targets.known_redirection_folders.push(folder);
                }
                Ok(vec![ShellRedirection {
                    command_id,
                    kind,
                    source_fd: None,
                    static_path: None,
                    target,
                    span: redirect_span,
                }])
            }
        }
    }

    /// Whether `pipeline` unconditionally terminates the shell (a plain unshadowed `exit` or
    /// `exit <digits>` with no redirections or extra arguments). `return` is intentionally
    /// excluded because top-level Bash continues executing after an invalid `return`.
    fn pipeline_always_exits(&self, pipeline: &ast::Pipeline) -> bool {
        if pipeline.bang || self.shell_input.functions.contains("exit") {
            return false;
        }
        let [ast::Command::Simple(simple)] = pipeline.seq.as_slice() else {
            return false;
        };
        if simple.prefix.is_some()
            || simple
                .word_or_name
                .as_ref()
                .is_none_or(|word| word.value != "exit")
        {
            return false;
        }
        let mut arg_count = 0_usize;
        for item in simple.suffix.iter().flat_map(|suffix| &suffix.0) {
            let ast::CommandPrefixOrSuffixItem::Word(word) = item else {
                return false;
            };
            arg_count += 1;
            if arg_count > 1
                || word.value.is_empty()
                || !word.value.bytes().all(|b| b.is_ascii_digit())
            {
                return false;
            }
        }
        true
    }

    fn apply_active_chdir_to_path(&self, path: String) -> Option<String> {
        if path.starts_with('/') {
            return Some(path);
        }
        match self.active_chdir.as_ref() {
            None => Some(path),
            Some(nested_shell::EnvChdir::Dynamic) => None,
            Some(nested_shell::EnvChdir::Static(dir)) if dir.is_empty() => None,
            Some(nested_shell::EnvChdir::Static(dir)) => {
                let trimmed = path.strip_prefix("./").unwrap_or(&path);
                Some(format!("{}/{trimmed}", dir.trim_end_matches('/')))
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
    command_span: ShellSourceSpan,
    executable: &ShellWord,
    arguments: &[ShellWord],
    assignments: &[ShellAssignment],
) -> Vec<ShellCommandMatchCandidate> {
    let mut candidates = vec![ShellCommandMatchCandidate {
        subject: source.to_owned(),
        kind: ShellCommandMatchCandidateKind::Original,
        transformation: None,
    }];
    let Some(executable_value) = static_word_value(executable) else {
        return candidates;
    };
    // An assignment prefix can change execution semantics; do not silently drop it.
    if !assignments.is_empty() {
        return candidates;
    }
    if let Some(arguments) = arguments
        .iter()
        .map(static_word_value)
        .collect::<Option<Vec<_>>>()
        && !std::iter::once(executable_value)
            .chain(arguments.iter().copied())
            .any(|word| word.is_empty() || word.chars().any(char::is_whitespace))
    {
        let canonical = std::iter::once(executable_value)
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
        return candidates;
    }
    // When the executable came from a variable (e.g. `"$BIN" test "$arg"`), also provide a
    // candidate with the resolved executable name so legacy command globs match consistently.
    if !executable_value.is_empty()
        && !executable_value.chars().any(char::is_whitespace)
        && let Some(rel_start) = executable.span().start.checked_sub(command_span.start)
        && let Some(rel_end) = executable.span().end.checked_sub(command_span.start)
        && let Some(prefix) = source.get(..rel_start as usize)
        && let Some(suffix) = source.get(rel_end as usize..)
    {
        let resolved = format!("{prefix}{executable_value}{suffix}");
        if resolved != source {
            candidates.push(ShellCommandMatchCandidate {
                subject: resolved,
                kind: ShellCommandMatchCandidateKind::Canonical,
                transformation: Some("resolved static executable variable".to_owned()),
            });
        }
    }
    candidates
}

/// First non-`--` filename argument of `source` / `.`, when it is a plain word.
fn source_file_argument(command: &ast::SimpleCommand) -> Option<&ast::Word> {
    let mut after_sep = false;
    let mut found: Option<&ast::Word> = None;
    for item in command.suffix.iter().flat_map(|suffix| &suffix.0) {
        match item {
            ast::CommandPrefixOrSuffixItem::Word(word) => {
                if found.is_none() && !after_sep && word.value == "--" {
                    after_sep = true;
                    continue;
                }
                if found.is_some() {
                    // Extra positional arguments (`source file arg1`) are not inlined.
                    return None;
                }
                found = Some(word);
            }
            ast::CommandPrefixOrSuffixItem::AssignmentWord(_, word) => {
                if found.is_some() {
                    return None;
                }
                found = Some(word);
            }
            ast::CommandPrefixOrSuffixItem::ProcessSubstitution(_, _) => return None,
            ast::CommandPrefixOrSuffixItem::IoRedirect(_) => {}
        }
    }
    found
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

/// Whether a redirection on a compound command feeds standard input from a file, process
/// substitution, or duplicated descriptor (other than `/dev/null`).
fn is_stdin_script_redirect(redirect: &ast::IoRedirect) -> bool {
    match redirect {
        ast::IoRedirect::File(
            None | Some(0),
            ast::IoFileRedirectKind::Read | ast::IoFileRedirectKind::ReadAndWrite,
            ast::IoFileRedirectTarget::Filename(word),
        ) => word.value != "/dev/null",
        ast::IoRedirect::File(
            None | Some(0),
            ast::IoFileRedirectKind::Read
            | ast::IoFileRedirectKind::ReadAndWrite
            | ast::IoFileRedirectKind::DuplicateInput,
            _,
        ) => true,
        _ => false,
    }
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
        for source in [
            "\"$cmd\" ok",
            "cmd=$(cat x); \"$cmd\" ok",
            "eval \"$SCRIPT\"",
        ] {
            let analysis = analyze(&ShellAnalysisRequest::posix(source)).unwrap();
            assert!(!analysis.completeness.is_complete());
        }
    }
}
