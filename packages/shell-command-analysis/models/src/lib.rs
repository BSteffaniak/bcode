#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Stable, parser-independent shell command analysis contracts.
//!
//! These types intentionally describe only policy-relevant shell behavior. They are not a mirror
//! of any parser's abstract syntax tree.

use serde::{Deserialize, Serialize};

pub mod wire;

/// The shell analysis wire types generated from `bpdl/shell-command-analysis.bpdl`, which
/// contracts carrying an analysis import.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/shell_command_analysis.rs"));
}

/// Current serialized shell analysis schema version.
pub const SHELL_ANALYSIS_SCHEMA_VERSION: u32 = 6;

/// Shell language selected for analysis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ShellDialect {
    /// POSIX shell syntax with what Bash adds to it.
    Posix,
}

/// Half-open UTF-8 byte range in shell source.
///
/// Ranges extracted from inside a command substitution or a nested shell are relative to that
/// script, not to the original source.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellSourceSpan {
    /// Inclusive start byte offset.
    pub start: u32,
    /// Exclusive end byte offset.
    pub end: u32,
}

impl ShellSourceSpan {
    /// Construct a source span.
    #[must_use]
    pub const fn new(start: u32, end: u32) -> Self {
        Self { start, end }
    }

    /// Return the span length in bytes.
    #[must_use]
    pub const fn len(self) -> u32 {
        self.end.saturating_sub(self.start)
    }

    /// Return whether the span is empty.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.start >= self.end
    }
}

/// Bounded resource limits applied to one analysis request.
///
/// The node, command and redirection counts start afresh in the script of each command substitution
/// and nested shell, so they do not bound the totals for the whole request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellAnalysisLimits {
    /// Maximum source length in bytes.
    pub max_source_bytes: u32,
    /// Maximum parser/adapter nodes visited.
    pub max_nodes: u32,
    /// Maximum shell syntax nesting depth.
    pub max_nesting_depth: u16,
    /// Maximum nesting depth of command substitutions traversed; not a total count.
    pub max_substitutions: u16,
    /// Maximum executable commands extracted.
    pub max_commands: u32,
    /// Maximum redirections extracted.
    pub max_redirections: u32,
}

impl Default for ShellAnalysisLimits {
    fn default() -> Self {
        Self {
            max_source_bytes: 256 * 1024,
            max_nodes: 16_384,
            max_nesting_depth: 128,
            max_substitutions: 512,
            max_commands: 4_096,
            max_redirections: 4_096,
        }
    }
}

/// Request to analyze one complete shell program.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellAnalysisRequest {
    /// Contract schema version expected by the caller.
    pub schema_version: u32,
    /// Exact source passed to the shell.
    pub source: String,
    /// Execution dialect.
    pub dialect: ShellDialect,
    /// Resource limits for this request.
    #[serde(default)]
    pub limits: ShellAnalysisLimits,
}

impl ShellAnalysisRequest {
    /// Construct a POSIX analysis request with default limits.
    #[must_use]
    pub fn posix(source: impl Into<String>) -> Self {
        Self {
            schema_version: SHELL_ANALYSIS_SCHEMA_VERSION,
            source: source.into(),
            dialect: ShellDialect::Posix,
            limits: ShellAnalysisLimits::default(),
        }
    }
}

/// Stable identifier for one extracted executable command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ShellCommandId(pub u32);

/// Parent syntax relationship for an extracted command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellCommandRelation {
    /// Top-level command.
    Root,
    /// Child of a grouped command or control-flow construct, including one inside a substitution.
    Nested,
    /// Command contained in a command substitution.
    CommandSubstitution,
    /// Command contained in a process substitution.
    ProcessSubstitution,
    /// Command in a script that another command hands to a shell, as of `sh -c` or `trap`.
    NestedShell,
}

/// A policy-relevant shell word.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ShellWord {
    /// A statically known word value.
    Static {
        /// Expanded literal value suitable for identity analysis.
        value: String,
        /// Source range for the original word.
        span: ShellSourceSpan,
    },
    /// A word whose complete value is not statically known.
    Dynamic {
        /// Parser-owned possible expanded argv shape. Required since analysis schema 2.
        shape: ShellArgumentShape,
        /// Expansion kinds that make the value dynamic.
        expansions: Vec<ShellExpansionKind>,
        /// Source range for the original word.
        span: ShellSourceSpan,
    },
}

impl ShellWord {
    /// Return this word's source span.
    #[must_use]
    pub const fn span(&self) -> ShellSourceSpan {
        match self {
            Self::Static { span, .. } | Self::Dynamic { span, .. } => *span,
        }
    }
}

/// Conservative argument-language facts; never resolved by executing shell code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ShellArgumentShape {
    /// Exactly one value, retaining proven literal boundaries around unknown contents.
    One {
        /// Literal prefix of every possible value.
        prefix: String,
        /// Literal suffix of every possible value.
        suffix: String,
    },
    /// Zero or more values of an unquoted pattern or brace list, all starting with its literal
    /// beginning.
    Paths {
        /// Literal, non-empty prefix of every possible value, up to letter case.
        prefix: String,
    },
    /// Zero or more arbitrary values (splitting, positional arrays, a pattern without a literal
    /// beginning, or unknown syntax).
    Many,
}

/// Expansion that prevents a shell word from being fully static.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ShellExpansionKind {
    /// Parameter expansion such as `$name`.
    Parameter,
    /// Command substitution such as `$(command)`.
    Command,
    /// Arithmetic expansion.
    Arithmetic,
    /// Tilde expansion dependent on runtime environment.
    Tilde,
    /// Process substitution.
    Process,
    /// Glob or pattern expansion.
    Pattern,
    /// Quoted text that cannot be decoded, such as `$'\xff'`.
    ///
    /// Expansions that are not analyzed are reported as
    /// [`ShellIncompleteReason::UnsupportedConstruct`] instead.
    Unsupported,
}

/// Assignment associated with a command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellAssignment {
    /// Assignment variable name, with the subscript of an array element, as in `list[0]`.
    pub name: String,
    /// Assignment value, which may be dynamic.
    ///
    /// For `name+=value`, this is only the appended part; just the source at `span` tells the two
    /// forms apart.
    pub value: ShellWord,
    /// Source range for the complete assignment.
    pub span: ShellSourceSpan,
}

/// Position of a command within its pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellPipelinePosition {
    /// Zero-based command index in the pipeline.
    pub index: u16,
    /// Number of commands in the pipeline.
    pub count: u16,
    /// Whether the pipeline's exit status is negated with `!`.
    pub negated: bool,
}

/// Control-flow and nesting context for an executable command.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellCommandContext {
    /// Position of a command that is itself a member of a pipeline of two or more commands. Absent
    /// for commands inside a group or compound command that is such a member.
    pub pipeline: Option<ShellPipelinePosition>,
    /// Whether the command is in an `&&`/`||` list, a pipeline of several commands, or an `if`,
    /// `case`, `while` or `until` construct. This includes parts that always run. A process
    /// substitution resets this, ignoring what surrounds it.
    pub conditional: bool,
    /// Whether the innermost list item holding the command ends in `&`. A group or compound command
    /// run with `&` does not pass this on to the commands inside it.
    pub background: bool,
    /// Number of enclosing loops, counted from the start of the innermost process substitution if
    /// there is one.
    pub loop_depth: u16,
    /// Number of enclosing command/process substitutions. A process substitution restarts the count
    /// at 1.
    pub substitution_depth: u16,
}

/// Origin of a command policy match candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellCommandMatchCandidateKind {
    /// Exact original command source slice.
    Original,
    /// Conservatively canonicalized syntax, without redirections and process substitutions.
    Canonical,
    /// Command-domain alias (reserved for explicit, compatibility-defined adapters).
    DomainAlias,
}

/// Candidate shell subject evaluated against wildcard command rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellCommandMatchCandidate {
    /// Candidate subject text.
    pub subject: String,
    /// Candidate origin.
    pub kind: ShellCommandMatchCandidateKind,
    /// Human-readable transformation label for diagnostics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transformation: Option<String>,
}

/// One independently executable shell command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellCommand {
    /// Stable identifier within this analysis result. Not unique around process substitutions: a
    /// command inside one can have the same value as the command containing it.
    pub id: ShellCommandId,
    /// Parent command when this command is nested inside another command's word or script. Commands
    /// nested further within a command substitution or a nested shell all name the command
    /// containing the outermost one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<ShellCommandId>,
    /// Relationship to the parent syntax node.
    pub relation: ShellCommandRelation,
    /// Exact source range for this command subject, including its assignments and redirections.
    pub span: ShellSourceSpan,
    /// Exact source slice for diagnostics.
    pub source: String,
    /// Executable word.
    pub executable: ShellWord,
    /// Argument words, excluding redirections. A process substitution stands as the unknown path
    /// that the program receives, and a word that reads like an assignment is an argument.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub arguments: Vec<ShellWord>,
    /// Environment/variable assignments preceding the executable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assignments: Vec<ShellAssignment>,
    /// Execution context.
    pub context: ShellCommandContext,
    /// Ordered policy match candidates, always retaining the original candidate.
    pub match_candidates: Vec<ShellCommandMatchCandidate>,
}

/// Shell redirection kind relevant to filesystem policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ShellRedirectionKind {
    /// Read from a file.
    Input,
    /// Open/truncate a file for output.
    OutputTruncate,
    /// Open a file for appended output.
    OutputAppend,
    /// Read and write a file.
    InputOutput,
    /// Duplicate or close a file descriptor, as `2>&1` and `>&-` do. A target that is not static
    /// can turn out to be a file: `>&word` writes one unless the word names a descriptor.
    Duplicate,
    /// Close a file descriptor.
    ///
    /// `bcode_shell_command_analysis` never produces this, not even for `>&-`.
    Close,
    /// Here-document input.
    HereDocument,
    /// Here-string input (non-POSIX extension).
    HereString,
}

/// Source or destination file descriptor in a redirection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellFileDescriptor(pub u16);

/// One syntax-derived shell redirection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellRedirection {
    /// Command that owns this redirection, when applicable. Inside a command substitution or a
    /// nested shell, this is numbered within that script and may not match the owner's
    /// [`ShellCommand::id`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_id: Option<ShellCommandId>,
    /// Redirection behavior.
    pub kind: ShellRedirectionKind,
    /// Explicit source descriptor, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_fd: Option<ShellFileDescriptor>,
    /// Target word or descriptor spelling; for a here-document, the delimiter.
    pub target: ShellWord,
    /// The target's value when it is fully literal. This is not always a path: it is also set for
    /// descriptor duplication and for here-documents (the delimiter). Absent for here-strings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub static_path: Option<String>,
    /// Source range ending where the target ends, with its start found by scanning back over the
    /// operator and descriptor. It does not include a here-document body.
    pub span: ShellSourceSpan,
}

/// Reason analysis could not prove complete coverage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ShellIncompleteReason {
    /// Executable identity depends on runtime expansion.
    DynamicExecutable { span: ShellSourceSpan },
    /// A construct can execute dynamically supplied shell source.
    DynamicShellSource { span: ShellSourceSpan },
    /// Syntax is not supported by the selected execution dialect or adapter.
    UnsupportedConstruct {
        construct: String,
        span: Option<ShellSourceSpan>,
    },
    /// A configured resource bound was exceeded.
    LimitExceeded {
        limit: ShellAnalysisLimitKind,
        maximum: u32,
    },
}

/// Analysis resource bound that was exceeded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellAnalysisLimitKind {
    /// Input source bytes.
    SourceBytes,
    /// Visited parser/adapter nodes.
    Nodes,
    /// Shell syntax nesting depth.
    NestingDepth,
    /// Nested substitutions.
    Substitutions,
    /// Extracted commands.
    Commands,
    /// Extracted redirections.
    Redirections,
}

/// Whether the analyzer recorded a gap in its coverage of execution-capable constructs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ShellAnalysisCompleteness {
    /// Every word that the shell expands was visited, and every command found there was extracted.
    /// What the programs themselves run, such as a script file or piped input, is not covered.
    Complete,
    /// Analysis produced useful facts but cannot authorize automatically.
    Incomplete { reasons: Vec<ShellIncompleteReason> },
}

impl ShellAnalysisCompleteness {
    /// Return whether this is [`Self::Complete`]; see that variant for what it does not cover.
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        matches!(self, Self::Complete)
    }
}

/// Non-fatal analysis diagnostic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellAnalysisDiagnostic {
    /// Stable diagnostic code.
    pub code: String,
    /// Human-readable diagnostic message.
    pub message: String,
    /// Related source range, if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span: Option<ShellSourceSpan>,
}

/// Successful shell analysis result, which may still be incomplete and therefore fail closed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellAnalysis {
    /// Serialized contract version.
    pub schema_version: u32,
    /// Analyzed dialect.
    pub dialect: ShellDialect,
    /// Exact original source.
    pub source: String,
    /// Extracted executable leaves in traversal order: those from a command substitution or a nested
    /// shell follow the command containing it, and those from a process substitution argument precede it.
    pub commands: Vec<ShellCommand>,
    /// Extracted redirections in traversal order, which can differ from source order.
    pub redirections: Vec<ShellRedirection>,
    /// Traversal completeness.
    pub completeness: ShellAnalysisCompleteness,
    /// Non-fatal diagnostics.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<ShellAnalysisDiagnostic>,
}

/// Analysis failure category independent of the parser implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ShellAnalysisErrorKind {
    /// Request contract version is unsupported.
    UnsupportedSchema,
    /// Requested dialect is unsupported on this implementation.
    UnsupportedDialect,
    /// Input exceeds source limits before parsing.
    SourceLimitExceeded,
    /// Shell source is syntactically invalid.
    Syntax,
    /// Parser failed without a safely usable partial result, or the analyzer rejected too deeply
    /// nested source.
    Parser,
}

/// Fatal shell analysis error represented entirely by Bcode-owned fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellAnalysisError {
    /// Stable error category.
    pub kind: ShellAnalysisErrorKind,
    /// Human-readable error message.
    pub message: String,
    /// Requested dialect.
    pub dialect: ShellDialect,
    /// Related source range, if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span: Option<ShellSourceSpan>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_and_result_round_trip_without_parser_types() {
        let request = ShellAnalysisRequest::posix("printf '%s\\n' ok");
        let encoded = serde_json::to_string(&request).unwrap();
        assert_eq!(
            serde_json::from_str::<ShellAnalysisRequest>(&encoded).unwrap(),
            request
        );

        let analysis = ShellAnalysis {
            schema_version: SHELL_ANALYSIS_SCHEMA_VERSION,
            dialect: ShellDialect::Posix,
            source: request.source.clone(),
            commands: vec![ShellCommand {
                id: ShellCommandId(0),
                parent_id: None,
                relation: ShellCommandRelation::Root,
                span: ShellSourceSpan::new(0, 19),
                source: request.source,
                executable: ShellWord::Static {
                    value: "printf".to_owned(),
                    span: ShellSourceSpan::new(0, 6),
                },
                arguments: Vec::new(),
                assignments: Vec::new(),
                context: ShellCommandContext::default(),
                match_candidates: vec![ShellCommandMatchCandidate {
                    subject: "printf '%s\\n' ok".to_owned(),
                    kind: ShellCommandMatchCandidateKind::Original,
                    transformation: None,
                }],
            }],
            redirections: Vec::new(),
            completeness: ShellAnalysisCompleteness::Complete,
            diagnostics: Vec::new(),
        };
        let encoded = serde_json::to_string(&analysis).unwrap();
        assert_eq!(
            serde_json::from_str::<ShellAnalysis>(&encoded).unwrap(),
            analysis
        );
    }

    #[test]
    fn every_contract_enum_variant_round_trips() {
        fn round_trip<T>(value: &T)
        where
            T: std::fmt::Debug + PartialEq + serde::Serialize + for<'de> serde::Deserialize<'de>,
        {
            let encoded = serde_json::to_string(value).unwrap();
            assert_eq!(&serde_json::from_str::<T>(&encoded).unwrap(), value);
        }

        round_trip(&ShellDialect::Posix);
        for value in [
            ShellCommandRelation::Root,
            ShellCommandRelation::Nested,
            ShellCommandRelation::CommandSubstitution,
            ShellCommandRelation::ProcessSubstitution,
            ShellCommandRelation::NestedShell,
        ] {
            round_trip(&value);
        }
        for value in [
            ShellExpansionKind::Parameter,
            ShellExpansionKind::Command,
            ShellExpansionKind::Arithmetic,
            ShellExpansionKind::Tilde,
            ShellExpansionKind::Process,
            ShellExpansionKind::Pattern,
        ] {
            round_trip(&value);
        }
        for value in [
            ShellCommandMatchCandidateKind::Original,
            ShellCommandMatchCandidateKind::Canonical,
            ShellCommandMatchCandidateKind::DomainAlias,
        ] {
            round_trip(&value);
        }
        for value in [
            ShellRedirectionKind::Input,
            ShellRedirectionKind::OutputTruncate,
            ShellRedirectionKind::OutputAppend,
            ShellRedirectionKind::InputOutput,
            ShellRedirectionKind::Duplicate,
            ShellRedirectionKind::Close,
            ShellRedirectionKind::HereDocument,
            ShellRedirectionKind::HereString,
        ] {
            round_trip(&value);
        }
        for value in [
            ShellAnalysisLimitKind::SourceBytes,
            ShellAnalysisLimitKind::Nodes,
            ShellAnalysisLimitKind::NestingDepth,
            ShellAnalysisLimitKind::Substitutions,
            ShellAnalysisLimitKind::Commands,
            ShellAnalysisLimitKind::Redirections,
        ] {
            round_trip(&value);
        }
        for value in [
            ShellAnalysisErrorKind::UnsupportedSchema,
            ShellAnalysisErrorKind::UnsupportedDialect,
            ShellAnalysisErrorKind::SourceLimitExceeded,
            ShellAnalysisErrorKind::Syntax,
            ShellAnalysisErrorKind::Parser,
        ] {
            round_trip(&value);
        }
    }

    #[test]
    fn symbolic_shapes_are_required_and_future_shapes_are_rejected() {
        for json in [
            r#"{"kind":"dynamic","expansions":["parameter"],"span":{"start":0,"end":1}}"#,
            r#"{"kind":"dynamic","shape":{"kind":"future"},"expansions":["parameter"],"span":{"start":0,"end":1}}"#,
        ] {
            assert!(serde_json::from_str::<ShellWord>(json).is_err());
        }
    }

    #[test]
    fn every_tagged_contract_shape_round_trips() {
        let span = ShellSourceSpan::new(1, 2);
        for value in [
            ShellWord::Static {
                value: "x".to_owned(),
                span,
            },
            ShellWord::Dynamic {
                shape: ShellArgumentShape::Many,
                expansions: vec![ShellExpansionKind::Parameter],
                span,
            },
        ] {
            let encoded = serde_json::to_string(&value).unwrap();
            assert_eq!(serde_json::from_str::<ShellWord>(&encoded).unwrap(), value);
        }
        for value in [
            ShellIncompleteReason::DynamicExecutable { span },
            ShellIncompleteReason::DynamicShellSource { span },
            ShellIncompleteReason::UnsupportedConstruct {
                construct: "test".to_owned(),
                span: Some(span),
            },
            ShellIncompleteReason::LimitExceeded {
                limit: ShellAnalysisLimitKind::Nodes,
                maximum: 1,
            },
        ] {
            let encoded = serde_json::to_string(&value).unwrap();
            assert_eq!(
                serde_json::from_str::<ShellIncompleteReason>(&encoded).unwrap(),
                value
            );
        }
        for value in [
            ShellAnalysisCompleteness::Complete,
            ShellAnalysisCompleteness::Incomplete {
                reasons: vec![ShellIncompleteReason::DynamicExecutable { span }],
            },
        ] {
            let encoded = serde_json::to_string(&value).unwrap();
            assert_eq!(
                serde_json::from_str::<ShellAnalysisCompleteness>(&encoded).unwrap(),
                value
            );
        }
    }

    #[test]
    fn source_span_helpers_cover_empty_and_nonempty_ranges() {
        let span = ShellSourceSpan::new(2, 7);
        assert_eq!(span.len(), 5);
        assert!(!span.is_empty());
        assert!(ShellSourceSpan::new(4, 4).is_empty());
        assert!(ShellSourceSpan::new(5, 4).is_empty());
    }

    #[test]
    fn default_limits_are_bounded() {
        let limits = ShellAnalysisLimits::default();
        assert!(limits.max_source_bytes > 0);
        assert!(limits.max_nodes > 0);
        assert!(limits.max_nesting_depth > 0);
        assert!(limits.max_substitutions > 0);
        assert!(limits.max_commands > 0);
        assert!(limits.max_redirections > 0);
    }
}
