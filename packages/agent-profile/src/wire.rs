//! Conversions between the agent policy domain types and `agent-profile/v1`'s generated
//! wire types.
//!
//! The policy evaluator, the daemon and the tool owners keep the domain types for what they
//! match on and build: tool policy operations (which hold the shell owner's domain analysis),
//! the authorization fact's metadata, and tool-call evaluations with their shell diagnostics
//! and remember options (the session's permission types). The contract and the authorization
//! fact carry the generated types, and each side converts at the boundary. Every conversion is
//! total.

use bcode_session_models::{
    PermissionRememberOption, PermissionRememberScope, PermissionRuleProposal, SessionId,
};

use crate::contract as wire;
use crate::{
    EvaluateToolCallRequest, EvaluateToolCallResponse, ShellPolicyDiagnostic,
    ToolPolicyAuthorizationMetadata, ToolPolicyOperation,
};

fn into_all<T, U: From<T>>(values: Vec<T>) -> Vec<U> {
    values.into_iter().map(U::from).collect()
}

impl From<bcode_tool::ToolCompatibilityAlias> for wire::ToolCompatibilityAlias {
    fn from(value: bcode_tool::ToolCompatibilityAlias) -> Self {
        Self {
            ecosystem: value.ecosystem,
            name: value.name,
        }
    }
}

impl From<wire::ToolCompatibilityAlias> for bcode_tool::ToolCompatibilityAlias {
    fn from(value: wire::ToolCompatibilityAlias) -> Self {
        Self::new(value.ecosystem, value.name)
    }
}

impl From<ToolPolicyOperation> for wire::ToolPolicyOperation {
    fn from(value: ToolPolicyOperation) -> Self {
        match value {
            ToolPolicyOperation::Command {
                command,
                working_directory,
                analysis,
                analysis_error,
            } => Self::Command {
                command,
                working_directory,
                analysis: analysis.map(Into::into),
                analysis_error: analysis_error.map(Into::into),
            },
            ToolPolicyOperation::Web { url } => Self::Web { url },
            ToolPolicyOperation::Read { paths } => Self::Read { paths },
            ToolPolicyOperation::ReadSessionArtifact { paths } => {
                Self::ReadSessionArtifact { paths }
            }
            ToolPolicyOperation::Search { paths } => Self::Search { paths },
            ToolPolicyOperation::Write { paths, category } => Self::Write { paths, category },
            ToolPolicyOperation::Process {
                executable,
                arguments,
                working_directory,
                read_paths,
                write_paths,
                network_urls,
            } => Self::Process {
                executable,
                arguments,
                working_directory,
                read_paths,
                write_paths,
                network_urls,
            },
            ToolPolicyOperation::Compound { operations } => Self::Compound {
                operations: into_all(operations),
            },
            ToolPolicyOperation::ReadOnly => Self::ReadOnly,
            ToolPolicyOperation::Mutating => Self::Mutating,
        }
    }
}

impl From<wire::ToolPolicyOperation> for ToolPolicyOperation {
    fn from(value: wire::ToolPolicyOperation) -> Self {
        match value {
            wire::ToolPolicyOperation::Command {
                command,
                working_directory,
                analysis,
                analysis_error,
            } => Self::Command {
                command,
                working_directory,
                analysis: analysis.map(Into::into),
                analysis_error: analysis_error.map(Into::into),
            },
            wire::ToolPolicyOperation::Web { url } => Self::Web { url },
            wire::ToolPolicyOperation::Read { paths } => Self::Read { paths },
            wire::ToolPolicyOperation::ReadSessionArtifact { paths } => {
                Self::ReadSessionArtifact { paths }
            }
            wire::ToolPolicyOperation::Search { paths } => Self::Search { paths },
            wire::ToolPolicyOperation::Write { paths, category } => Self::Write { paths, category },
            wire::ToolPolicyOperation::Process {
                executable,
                arguments,
                working_directory,
                read_paths,
                write_paths,
                network_urls,
            } => Self::Process {
                executable,
                arguments,
                working_directory,
                read_paths,
                write_paths,
                network_urls,
            },
            wire::ToolPolicyOperation::Compound { operations } => Self::Compound {
                operations: into_all(operations),
            },
            wire::ToolPolicyOperation::ReadOnly => Self::ReadOnly,
            wire::ToolPolicyOperation::Mutating => Self::Mutating,
        }
    }
}

impl From<ToolPolicyAuthorizationMetadata> for wire::ToolPolicyAuthorizationMetadata {
    fn from(value: ToolPolicyAuthorizationMetadata) -> Self {
        Self {
            requires_permission: value.requires_permission,
            aliases: value.aliases,
            compatibility_aliases: into_all(value.compatibility_aliases),
            capabilities: value.capabilities,
            permission_category: value.permission_category,
            operation: value.operation.into(),
            summary: value.summary,
        }
    }
}

impl From<wire::ToolPolicyAuthorizationMetadata> for ToolPolicyAuthorizationMetadata {
    fn from(value: wire::ToolPolicyAuthorizationMetadata) -> Self {
        Self {
            requires_permission: value.requires_permission,
            aliases: value.aliases,
            compatibility_aliases: into_all(value.compatibility_aliases),
            capabilities: value.capabilities,
            permission_category: value.permission_category,
            operation: value.operation.into(),
            summary: value.summary,
        }
    }
}

impl From<EvaluateToolCallRequest> for wire::EvaluateToolCallRequest {
    fn from(value: EvaluateToolCallRequest) -> Self {
        Self {
            session_id: value.session_id.into(),
            agent_id: value.agent_id,
            client_profile: value.client_profile,
            tool_name: value.tool_name,
            operation: value.operation.into(),
            aliases: value.aliases,
            requires_permission: value.requires_permission,
            claimed: value.claimed,
            policy_profile: value.policy_profile,
            cwd: value.cwd,
            authorized_worktree: value.authorized_worktree,
            effective_config_toml: value.effective_config_toml.map(|config| *config),
        }
    }
}

impl From<wire::EvaluateToolCallRequest> for EvaluateToolCallRequest {
    fn from(value: wire::EvaluateToolCallRequest) -> Self {
        Self {
            session_id: SessionId::from(value.session_id),
            agent_id: value.agent_id,
            client_profile: value.client_profile,
            tool_name: value.tool_name,
            operation: value.operation.into(),
            aliases: value.aliases,
            requires_permission: value.requires_permission,
            claimed: value.claimed,
            policy_profile: value.policy_profile,
            cwd: value.cwd,
            authorized_worktree: value.authorized_worktree,
            effective_config_toml: value.effective_config_toml.map(Box::new),
        }
    }
}

impl From<ShellPolicyDiagnostic> for wire::ShellPolicyDiagnostic {
    fn from(value: ShellPolicyDiagnostic) -> Self {
        Self {
            original_source: value.original_source,
            subject: value.subject,
            span: value.span.map(Into::into),
            dialect: value.dialect.into(),
            match_candidate: value.match_candidate,
            matched_rule: value.matched_rule,
            rule_action: value.rule_action,
            match_certainty: value.match_certainty,
            subject_kind: value.subject_kind,
            subject_decision: value.subject_decision,
            aggregate_decision: value.aggregate_decision,
            remember_patterns: value.remember_patterns,
            aggregate_reason: value.aggregate_reason,
        }
    }
}

impl From<wire::ShellPolicyDiagnostic> for ShellPolicyDiagnostic {
    fn from(value: wire::ShellPolicyDiagnostic) -> Self {
        Self {
            original_source: value.original_source,
            subject: value.subject,
            span: value.span.map(Into::into),
            dialect: value.dialect.into(),
            match_candidate: value.match_candidate,
            matched_rule: value.matched_rule,
            rule_action: value.rule_action,
            match_certainty: value.match_certainty,
            subject_kind: value.subject_kind,
            subject_decision: value.subject_decision,
            aggregate_decision: value.aggregate_decision,
            remember_patterns: value.remember_patterns,
            aggregate_reason: value.aggregate_reason,
        }
    }
}

impl From<PermissionRememberOption> for wire::PermissionRememberOption {
    fn from(value: PermissionRememberOption) -> Self {
        Self {
            scope: match value.scope {
                PermissionRememberScope::ExactUrls => wire::PermissionRememberScope::ExactUrls,
                PermissionRememberScope::Hosts => wire::PermissionRememberScope::Hosts,
            },
            rules: value
                .rules
                .into_iter()
                .map(|rule| wire::PermissionRuleProposal {
                    category: rule.category,
                    pattern: rule.pattern,
                    action: rule.action,
                })
                .collect(),
        }
    }
}

impl From<wire::PermissionRememberOption> for PermissionRememberOption {
    fn from(value: wire::PermissionRememberOption) -> Self {
        Self {
            scope: match value.scope {
                wire::PermissionRememberScope::ExactUrls => PermissionRememberScope::ExactUrls,
                wire::PermissionRememberScope::Hosts => PermissionRememberScope::Hosts,
            },
            rules: value
                .rules
                .into_iter()
                .map(|rule| PermissionRuleProposal {
                    category: rule.category,
                    pattern: rule.pattern,
                    action: rule.action,
                })
                .collect(),
        }
    }
}

impl From<EvaluateToolCallResponse> for wire::EvaluateToolCallResponse {
    fn from(value: EvaluateToolCallResponse) -> Self {
        Self {
            decision: value.decision,
            reason: value.reason,
            shell: value.shell.map(Into::into),
            uncertain: value.uncertain,
            resources: value.resources,
            remember_options: into_all(value.remember_options),
            never_asks: value.never_asks,
            would_ask: value.would_ask,
            configuration_problem: value.configuration_problem,
        }
    }
}

impl From<wire::EvaluateToolCallResponse> for EvaluateToolCallResponse {
    fn from(value: wire::EvaluateToolCallResponse) -> Self {
        Self {
            decision: value.decision,
            reason: value.reason,
            shell: value.shell.map(Into::into),
            uncertain: value.uncertain,
            resources: value.resources,
            remember_options: into_all(value.remember_options),
            never_asks: value.never_asks,
            would_ask: value.would_ask,
            configuration_problem: value.configuration_problem,
        }
    }
}

/// The `evaluate-tool-call` request frame for `request`.
#[must_use]
pub fn evaluate_tool_call_request(
    request: EvaluateToolCallRequest,
) -> wire::client::EvaluateToolCallRequest {
    wire::client::EvaluateToolCallRequest {
        request: request.into(),
    }
}

/// The `select-readable-paths` request frame for `paths` that `call` found.
#[must_use]
pub fn select_readable_paths_request(
    call: EvaluateToolCallRequest,
    paths: Vec<String>,
) -> wire::client::SelectReadablePathsRequest {
    wire::client::SelectReadablePathsRequest {
        request: wire::SelectReadablePathsRequest {
            call: call.into(),
            paths,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_shell_command_analysis_models::{
        ShellAnalysis, ShellAnalysisCompleteness, ShellAnalysisError, ShellAnalysisErrorKind,
        ShellDialect, ShellSourceSpan,
    };

    fn operations() -> Vec<ToolPolicyOperation> {
        let leaves = vec![
            ToolPolicyOperation::Command {
                command: Some("ls".to_owned()),
                working_directory: Some("sub".to_owned()),
                analysis: Some(ShellAnalysis {
                    schema_version:
                        bcode_shell_command_analysis_models::SHELL_ANALYSIS_SCHEMA_VERSION,
                    dialect: ShellDialect::Posix,
                    source: "ls".to_owned(),
                    commands: Vec::new(),
                    redirections: Vec::new(),
                    completeness: ShellAnalysisCompleteness::Complete,
                    diagnostics: Vec::new(),
                }),
                analysis_error: None,
            },
            ToolPolicyOperation::Command {
                command: None,
                working_directory: None,
                analysis: None,
                analysis_error: Some(ShellAnalysisError {
                    kind: ShellAnalysisErrorKind::Syntax,
                    message: "m".to_owned(),
                    dialect: ShellDialect::Posix,
                    span: None,
                }),
            },
            ToolPolicyOperation::Web {
                url: Some("https://example.com".to_owned()),
            },
            ToolPolicyOperation::Read {
                paths: vec!["a".to_owned()],
            },
            ToolPolicyOperation::ReadSessionArtifact {
                paths: vec!["c".to_owned()],
            },
            ToolPolicyOperation::Search {
                paths: vec!["d".to_owned()],
            },
            ToolPolicyOperation::Write {
                paths: vec!["b".to_owned()],
                category: "edit".to_owned(),
            },
            ToolPolicyOperation::Process {
                executable: "git".to_owned(),
                arguments: vec!["status".to_owned()],
                working_directory: Some("/w".to_owned()),
                read_paths: vec!["r".to_owned()],
                write_paths: vec!["w".to_owned()],
                network_urls: vec!["https://n".to_owned()],
            },
            ToolPolicyOperation::ReadOnly,
            ToolPolicyOperation::Mutating,
        ];
        let mut all = leaves.clone();
        all.push(ToolPolicyOperation::Compound { operations: leaves });
        all
    }

    #[test]
    fn operations_cross_the_wire_and_back() {
        for operation in operations() {
            let crossed = wire::ToolPolicyOperation::from(operation.clone());
            let json = serde_json::to_value(&crossed).unwrap();
            assert_eq!(
                ToolPolicyOperation::from(
                    serde_json::from_value::<wire::ToolPolicyOperation>(json).unwrap()
                ),
                operation
            );
        }
        // Unit cases are tagged like every other case.
        assert_eq!(
            serde_json::to_value(wire::ToolPolicyOperation::ReadOnly).unwrap(),
            serde_json::json!({"kind": "read_only"})
        );
    }

    #[test]
    fn evaluations_cross_the_wire_and_back() {
        let request = EvaluateToolCallRequest {
            session_id: SessionId::new(),
            agent_id: "build".to_owned(),
            client_profile: Some("app.reviewer".to_owned()),
            tool_name: "shell.run".to_owned(),
            operation: ToolPolicyOperation::Mutating,
            aliases: vec!["bash".to_owned()],
            requires_permission: true,
            claimed: true,
            policy_profile: Some(
                crate::agent_policy_profile_identity("p", "build", "a".repeat(64)).unwrap(),
            ),
            cwd: Some("/w".to_owned()),
            authorized_worktree: Some("/w-task".to_owned()),
            effective_config_toml: Some(Box::new("x = 1".to_owned())),
        };
        assert_eq!(
            EvaluateToolCallRequest::from(wire::EvaluateToolCallRequest::from(request.clone())),
            request
        );
        let response = EvaluateToolCallResponse {
            decision: crate::AgentDecision::Ask,
            reason: Some("why".to_owned()),
            shell: Some(ShellPolicyDiagnostic {
                original_source: "rm x".to_owned(),
                subject: "rm x".to_owned(),
                span: Some(ShellSourceSpan::new(0, 4)),
                dialect: ShellDialect::Posix,
                match_candidate: "rm x".to_owned(),
                matched_rule: "rm *".to_owned(),
                rule_action: Some(crate::AgentDecision::Deny),
                match_certainty: Some("definite".to_owned()),
                subject_kind: crate::ShellPolicySubjectKind::Redirection,
                subject_decision: crate::AgentDecision::Deny,
                aggregate_decision: crate::AgentDecision::Deny,
                remember_patterns: vec!["rm x".to_owned()],
                aggregate_reason: "denied".to_owned(),
            }),
            uncertain: true,
            resources: vec!["https://example.com".to_owned()],
            remember_options: vec![
                PermissionRememberOption {
                    scope: PermissionRememberScope::Hosts,
                    rules: vec![PermissionRuleProposal {
                        category: "web".to_owned(),
                        pattern: "example.com".to_owned(),
                        action: "allow".to_owned(),
                    }],
                },
                PermissionRememberOption {
                    scope: PermissionRememberScope::ExactUrls,
                    rules: Vec::new(),
                },
            ],
            never_asks: true,
            would_ask: true,
            configuration_problem: None,
        };
        assert_eq!(
            EvaluateToolCallResponse::from(wire::EvaluateToolCallResponse::from(response.clone())),
            response
        );
    }
}
