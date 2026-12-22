//! Conversions between the shell analysis domain types and the generated wire types of
//! `bpdl/shell-command-analysis.bpdl`.
//!
//! The parser and the policy evaluator keep the domain types (with their constructors,
//! copies and exhaustive matches); contracts that carry an analysis, such as the agent policy
//! authorization fact and the agent-profile contract, carry the generated types and convert at
//! the boundary. Every conversion is total: the two describe the same values.

use crate::bpdl::shell_analysis as wire;
use crate::{
    ShellAnalysis, ShellAnalysisCompleteness, ShellAnalysisDiagnostic, ShellAnalysisError,
    ShellAnalysisErrorKind, ShellAnalysisLimitKind, ShellArgumentShape, ShellAssignment,
    ShellCommand, ShellCommandContext, ShellCommandId, ShellCommandMatchCandidate,
    ShellCommandMatchCandidateKind, ShellCommandRelation, ShellDialect, ShellExpansionKind,
    ShellFileDescriptor, ShellIncompleteReason, ShellPipelinePosition, ShellRedirection,
    ShellRedirectionKind, ShellSourceSpan, ShellWord,
};

/// Map unit-only enums of identical cases in both directions.
macro_rules! same_cases {
    ($($domain:ident { $($case:ident),+ $(,)? })+) => {
        $(
            impl From<$domain> for wire::$domain {
                fn from(value: $domain) -> Self {
                    match value {
                        $($domain::$case => Self::$case,)+
                    }
                }
            }

            impl From<wire::$domain> for $domain {
                fn from(value: wire::$domain) -> Self {
                    match value {
                        $(wire::$domain::$case => Self::$case,)+
                    }
                }
            }
        )+
    };
}

same_cases! {
    ShellDialect { Posix }
    ShellCommandRelation {
        Root, Nested, CommandSubstitution, ProcessSubstitution, NestedShell
    }
    ShellExpansionKind {
        Parameter, Command, Arithmetic, Tilde, Process, Pattern, Unsupported
    }
    ShellCommandMatchCandidateKind { Original, Canonical, DomainAlias }
    ShellRedirectionKind {
        Input, OutputTruncate, OutputAppend, InputOutput, Duplicate, Close, HereDocument,
        HereString
    }
    ShellAnalysisLimitKind {
        SourceBytes, Nodes, NestingDepth, Substitutions, Commands, Redirections
    }
    ShellAnalysisErrorKind {
        UnsupportedSchema, UnsupportedDialect, SourceLimitExceeded, Syntax, Parser
    }
}

fn into_all<T, U: From<T>>(values: Vec<T>) -> Vec<U> {
    values.into_iter().map(U::from).collect()
}

impl From<ShellSourceSpan> for wire::ShellSourceSpan {
    fn from(value: ShellSourceSpan) -> Self {
        Self {
            start: value.start,
            end: value.end,
        }
    }
}

impl From<wire::ShellSourceSpan> for ShellSourceSpan {
    fn from(value: wire::ShellSourceSpan) -> Self {
        Self::new(value.start, value.end)
    }
}

impl From<ShellCommandId> for wire::ShellCommandId {
    fn from(value: ShellCommandId) -> Self {
        Self(value.0)
    }
}

impl From<wire::ShellCommandId> for ShellCommandId {
    fn from(value: wire::ShellCommandId) -> Self {
        Self(value.0)
    }
}

impl From<ShellFileDescriptor> for wire::ShellFileDescriptor {
    fn from(value: ShellFileDescriptor) -> Self {
        Self(value.0)
    }
}

impl From<wire::ShellFileDescriptor> for ShellFileDescriptor {
    fn from(value: wire::ShellFileDescriptor) -> Self {
        Self(value.0)
    }
}

impl From<ShellArgumentShape> for wire::ShellArgumentShape {
    fn from(value: ShellArgumentShape) -> Self {
        match value {
            ShellArgumentShape::One { prefix, suffix } => Self::One { prefix, suffix },
            ShellArgumentShape::Paths { prefix } => Self::Paths { prefix },
            ShellArgumentShape::Many => Self::Many,
        }
    }
}

impl From<wire::ShellArgumentShape> for ShellArgumentShape {
    fn from(value: wire::ShellArgumentShape) -> Self {
        match value {
            wire::ShellArgumentShape::One { prefix, suffix } => Self::One { prefix, suffix },
            wire::ShellArgumentShape::Paths { prefix } => Self::Paths { prefix },
            wire::ShellArgumentShape::Many => Self::Many,
        }
    }
}

impl From<ShellWord> for wire::ShellWord {
    fn from(value: ShellWord) -> Self {
        match value {
            ShellWord::Static { value, span } => Self::Static {
                value,
                span: span.into(),
            },
            ShellWord::Dynamic {
                shape,
                expansions,
                span,
            } => Self::Dynamic {
                shape: shape.into(),
                expansions: into_all(expansions),
                span: span.into(),
            },
        }
    }
}

impl From<wire::ShellWord> for ShellWord {
    fn from(value: wire::ShellWord) -> Self {
        match value {
            wire::ShellWord::Static { value, span } => Self::Static {
                value,
                span: span.into(),
            },
            wire::ShellWord::Dynamic {
                shape,
                expansions,
                span,
            } => Self::Dynamic {
                shape: shape.into(),
                expansions: into_all(expansions),
                span: span.into(),
            },
        }
    }
}

impl From<ShellAssignment> for wire::ShellAssignment {
    fn from(value: ShellAssignment) -> Self {
        Self {
            name: value.name,
            value: value.value.into(),
            span: value.span.into(),
        }
    }
}

impl From<wire::ShellAssignment> for ShellAssignment {
    fn from(value: wire::ShellAssignment) -> Self {
        Self {
            name: value.name,
            value: value.value.into(),
            span: value.span.into(),
        }
    }
}

impl From<ShellPipelinePosition> for wire::ShellPipelinePosition {
    fn from(value: ShellPipelinePosition) -> Self {
        Self {
            index: value.index,
            count: value.count,
            negated: value.negated,
        }
    }
}

impl From<wire::ShellPipelinePosition> for ShellPipelinePosition {
    fn from(value: wire::ShellPipelinePosition) -> Self {
        Self {
            index: value.index,
            count: value.count,
            negated: value.negated,
        }
    }
}

impl From<ShellCommandContext> for wire::ShellCommandContext {
    fn from(value: ShellCommandContext) -> Self {
        Self {
            pipeline: value.pipeline.map(Into::into),
            conditional: value.conditional,
            background: value.background,
            loop_depth: value.loop_depth,
            substitution_depth: value.substitution_depth,
        }
    }
}

impl From<wire::ShellCommandContext> for ShellCommandContext {
    fn from(value: wire::ShellCommandContext) -> Self {
        Self {
            pipeline: value.pipeline.map(Into::into),
            conditional: value.conditional,
            background: value.background,
            loop_depth: value.loop_depth,
            substitution_depth: value.substitution_depth,
        }
    }
}

impl From<ShellCommandMatchCandidate> for wire::ShellCommandMatchCandidate {
    fn from(value: ShellCommandMatchCandidate) -> Self {
        Self {
            subject: value.subject,
            kind: value.kind.into(),
            transformation: value.transformation,
        }
    }
}

impl From<wire::ShellCommandMatchCandidate> for ShellCommandMatchCandidate {
    fn from(value: wire::ShellCommandMatchCandidate) -> Self {
        Self {
            subject: value.subject,
            kind: value.kind.into(),
            transformation: value.transformation,
        }
    }
}

impl From<ShellCommand> for wire::ShellCommand {
    fn from(value: ShellCommand) -> Self {
        Self {
            id: value.id.into(),
            parent_id: value.parent_id.map(Into::into),
            relation: value.relation.into(),
            span: value.span.into(),
            source: value.source,
            executable: value.executable.into(),
            arguments: into_all(value.arguments),
            assignments: into_all(value.assignments),
            context: value.context.into(),
            match_candidates: into_all(value.match_candidates),
        }
    }
}

impl From<wire::ShellCommand> for ShellCommand {
    fn from(value: wire::ShellCommand) -> Self {
        Self {
            id: value.id.into(),
            parent_id: value.parent_id.map(Into::into),
            relation: value.relation.into(),
            span: value.span.into(),
            source: value.source,
            executable: value.executable.into(),
            arguments: into_all(value.arguments),
            assignments: into_all(value.assignments),
            context: value.context.into(),
            match_candidates: into_all(value.match_candidates),
        }
    }
}

impl From<ShellRedirection> for wire::ShellRedirection {
    fn from(value: ShellRedirection) -> Self {
        Self {
            command_id: value.command_id.map(Into::into),
            kind: value.kind.into(),
            source_fd: value.source_fd.map(Into::into),
            target: value.target.into(),
            static_path: value.static_path,
            span: value.span.into(),
        }
    }
}

impl From<wire::ShellRedirection> for ShellRedirection {
    fn from(value: wire::ShellRedirection) -> Self {
        Self {
            command_id: value.command_id.map(Into::into),
            kind: value.kind.into(),
            source_fd: value.source_fd.map(Into::into),
            target: value.target.into(),
            static_path: value.static_path,
            span: value.span.into(),
        }
    }
}

impl From<ShellIncompleteReason> for wire::ShellIncompleteReason {
    fn from(value: ShellIncompleteReason) -> Self {
        match value {
            ShellIncompleteReason::DynamicExecutable { span } => {
                Self::DynamicExecutable { span: span.into() }
            }
            ShellIncompleteReason::DynamicShellSource { span } => {
                Self::DynamicShellSource { span: span.into() }
            }
            ShellIncompleteReason::UnsupportedConstruct { construct, span } => {
                Self::UnsupportedConstruct {
                    construct,
                    span: span.map(Into::into),
                }
            }
            ShellIncompleteReason::LimitExceeded { limit, maximum } => Self::LimitExceeded {
                limit: limit.into(),
                maximum,
            },
        }
    }
}

impl From<wire::ShellIncompleteReason> for ShellIncompleteReason {
    fn from(value: wire::ShellIncompleteReason) -> Self {
        match value {
            wire::ShellIncompleteReason::DynamicExecutable { span } => {
                Self::DynamicExecutable { span: span.into() }
            }
            wire::ShellIncompleteReason::DynamicShellSource { span } => {
                Self::DynamicShellSource { span: span.into() }
            }
            wire::ShellIncompleteReason::UnsupportedConstruct { construct, span } => {
                Self::UnsupportedConstruct {
                    construct,
                    span: span.map(Into::into),
                }
            }
            wire::ShellIncompleteReason::LimitExceeded { limit, maximum } => Self::LimitExceeded {
                limit: limit.into(),
                maximum,
            },
        }
    }
}

impl From<ShellAnalysisCompleteness> for wire::ShellAnalysisCompleteness {
    fn from(value: ShellAnalysisCompleteness) -> Self {
        match value {
            ShellAnalysisCompleteness::Complete => Self::Complete,
            ShellAnalysisCompleteness::Incomplete { reasons } => Self::Incomplete {
                reasons: into_all(reasons),
            },
        }
    }
}

impl From<wire::ShellAnalysisCompleteness> for ShellAnalysisCompleteness {
    fn from(value: wire::ShellAnalysisCompleteness) -> Self {
        match value {
            wire::ShellAnalysisCompleteness::Complete => Self::Complete,
            wire::ShellAnalysisCompleteness::Incomplete { reasons } => Self::Incomplete {
                reasons: into_all(reasons),
            },
        }
    }
}

impl From<ShellAnalysisDiagnostic> for wire::ShellAnalysisDiagnostic {
    fn from(value: ShellAnalysisDiagnostic) -> Self {
        Self {
            code: value.code,
            message: value.message,
            span: value.span.map(Into::into),
        }
    }
}

impl From<wire::ShellAnalysisDiagnostic> for ShellAnalysisDiagnostic {
    fn from(value: wire::ShellAnalysisDiagnostic) -> Self {
        Self {
            code: value.code,
            message: value.message,
            span: value.span.map(Into::into),
        }
    }
}

impl From<ShellAnalysis> for wire::ShellAnalysis {
    fn from(value: ShellAnalysis) -> Self {
        Self {
            schema_version: value.schema_version,
            dialect: value.dialect.into(),
            source: value.source,
            commands: into_all(value.commands),
            redirections: into_all(value.redirections),
            completeness: value.completeness.into(),
            diagnostics: into_all(value.diagnostics),
        }
    }
}

impl From<wire::ShellAnalysis> for ShellAnalysis {
    fn from(value: wire::ShellAnalysis) -> Self {
        Self {
            schema_version: value.schema_version,
            dialect: value.dialect.into(),
            source: value.source,
            commands: into_all(value.commands),
            redirections: into_all(value.redirections),
            completeness: value.completeness.into(),
            diagnostics: into_all(value.diagnostics),
        }
    }
}

impl From<ShellAnalysisError> for wire::ShellAnalysisError {
    fn from(value: ShellAnalysisError) -> Self {
        Self {
            kind: value.kind.into(),
            message: value.message,
            dialect: value.dialect.into(),
            span: value.span.map(Into::into),
        }
    }
}

impl From<wire::ShellAnalysisError> for ShellAnalysisError {
    fn from(value: wire::ShellAnalysisError) -> Self {
        Self {
            kind: value.kind.into(),
            message: value.message,
            dialect: value.dialect.into(),
            span: value.span.map(Into::into),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(start: u32, end: u32) -> ShellSourceSpan {
        ShellSourceSpan::new(start, end)
    }

    /// An analysis reaching every type and case the wire describes. One fixture keeps every
    /// case visible together.
    #[allow(clippy::too_many_lines)]
    fn analysis() -> ShellAnalysis {
        let dynamic = |shape| ShellWord::Dynamic {
            shape,
            expansions: vec![
                ShellExpansionKind::Parameter,
                ShellExpansionKind::Command,
                ShellExpansionKind::Arithmetic,
                ShellExpansionKind::Tilde,
                ShellExpansionKind::Process,
                ShellExpansionKind::Pattern,
                ShellExpansionKind::Unsupported,
            ],
            span: span(4, 9),
        };
        let relations = [
            ShellCommandRelation::Root,
            ShellCommandRelation::Nested,
            ShellCommandRelation::CommandSubstitution,
            ShellCommandRelation::ProcessSubstitution,
            ShellCommandRelation::NestedShell,
        ];
        let commands = relations
            .into_iter()
            .zip(0..)
            .map(|(relation, id)| ShellCommand {
                id: ShellCommandId(id),
                parent_id: (id > 0).then(|| ShellCommandId(id - 1)),
                relation,
                span: span(0, 9),
                source: "echo $x".to_owned(),
                executable: ShellWord::Static {
                    value: "echo".to_owned(),
                    span: span(0, 4),
                },
                arguments: vec![
                    dynamic(ShellArgumentShape::One {
                        prefix: "a".to_owned(),
                        suffix: "b".to_owned(),
                    }),
                    dynamic(ShellArgumentShape::Paths {
                        prefix: "src/".to_owned(),
                    }),
                    dynamic(ShellArgumentShape::Many),
                ],
                assignments: vec![ShellAssignment {
                    name: "X".to_owned(),
                    value: ShellWord::Static {
                        value: "1".to_owned(),
                        span: span(2, 3),
                    },
                    span: span(0, 3),
                }],
                context: ShellCommandContext {
                    pipeline: (id % 2 == 0).then_some(ShellPipelinePosition {
                        index: 0,
                        count: 2,
                        negated: true,
                    }),
                    conditional: true,
                    background: false,
                    loop_depth: 1,
                    substitution_depth: 2,
                },
                match_candidates: [
                    ShellCommandMatchCandidateKind::Original,
                    ShellCommandMatchCandidateKind::Canonical,
                    ShellCommandMatchCandidateKind::DomainAlias,
                ]
                .into_iter()
                .map(|kind| ShellCommandMatchCandidate {
                    subject: "echo".to_owned(),
                    kind,
                    transformation: Some("t".to_owned()),
                })
                .collect(),
            })
            .collect();
        let redirections = [
            ShellRedirectionKind::Input,
            ShellRedirectionKind::OutputTruncate,
            ShellRedirectionKind::OutputAppend,
            ShellRedirectionKind::InputOutput,
            ShellRedirectionKind::Duplicate,
            ShellRedirectionKind::Close,
            ShellRedirectionKind::HereDocument,
            ShellRedirectionKind::HereString,
        ]
        .into_iter()
        .map(|kind| ShellRedirection {
            command_id: Some(ShellCommandId(0)),
            kind,
            source_fd: Some(ShellFileDescriptor(2)),
            target: ShellWord::Static {
                value: "out".to_owned(),
                span: span(10, 13),
            },
            static_path: Some("out".to_owned()),
            span: span(9, 13),
        })
        .collect();
        let limits = [
            ShellAnalysisLimitKind::SourceBytes,
            ShellAnalysisLimitKind::Nodes,
            ShellAnalysisLimitKind::NestingDepth,
            ShellAnalysisLimitKind::Substitutions,
            ShellAnalysisLimitKind::Commands,
            ShellAnalysisLimitKind::Redirections,
        ];
        let mut reasons = vec![
            ShellIncompleteReason::DynamicExecutable { span: span(0, 1) },
            ShellIncompleteReason::DynamicShellSource { span: span(1, 2) },
            ShellIncompleteReason::UnsupportedConstruct {
                construct: "coproc".to_owned(),
                span: None,
            },
        ];
        reasons.extend(
            limits
                .into_iter()
                .map(|limit| ShellIncompleteReason::LimitExceeded { limit, maximum: 3 }),
        );
        ShellAnalysis {
            schema_version: crate::SHELL_ANALYSIS_SCHEMA_VERSION,
            dialect: ShellDialect::Posix,
            source: "X=1 echo $x > out".to_owned(),
            commands,
            redirections,
            completeness: ShellAnalysisCompleteness::Incomplete { reasons },
            diagnostics: vec![ShellAnalysisDiagnostic {
                code: "c".to_owned(),
                message: "m".to_owned(),
                span: Some(span(0, 1)),
            }],
        }
    }

    #[test]
    fn analyses_cross_the_wire_and_back_with_their_json_unchanged() {
        let analysis = analysis();
        let crossed = wire::ShellAnalysis::from(analysis.clone());
        // The wire reads what the domain writes, and writes what the domain reads.
        let domain_json = serde_json::to_value(&analysis).unwrap();
        assert_eq!(
            serde_json::from_value::<wire::ShellAnalysis>(domain_json).unwrap(),
            crossed
        );
        assert_eq!(
            serde_json::from_value::<ShellAnalysis>(serde_json::to_value(&crossed).unwrap())
                .unwrap(),
            analysis
        );
        assert_eq!(ShellAnalysis::from(crossed), analysis);
        let complete = ShellAnalysis {
            completeness: ShellAnalysisCompleteness::Complete,
            ..analysis
        };
        assert_eq!(
            ShellAnalysis::from(wire::ShellAnalysis::from(complete.clone())),
            complete
        );
    }

    #[test]
    fn errors_cross_the_wire_and_back() {
        for kind in [
            ShellAnalysisErrorKind::UnsupportedSchema,
            ShellAnalysisErrorKind::UnsupportedDialect,
            ShellAnalysisErrorKind::SourceLimitExceeded,
            ShellAnalysisErrorKind::Syntax,
            ShellAnalysisErrorKind::Parser,
        ] {
            let error = ShellAnalysisError {
                kind,
                message: "m".to_owned(),
                dialect: ShellDialect::Posix,
                span: Some(span(1, 2)),
            };
            let crossed = wire::ShellAnalysisError::from(error.clone());
            assert_eq!(
                serde_json::from_value::<wire::ShellAnalysisError>(
                    serde_json::to_value(&error).unwrap()
                )
                .unwrap(),
                crossed
            );
            assert_eq!(ShellAnalysisError::from(crossed), error);
        }
    }
}
