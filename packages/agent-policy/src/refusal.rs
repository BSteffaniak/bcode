//! What an agent is told instead of a question when nobody is there to answer it.

use crate::PolicyEvaluation;
use bcode_agent_profile::{
    AgentDecision, EvaluateToolCallRequest, ShellPolicyDiagnostic, ShellPolicySubjectKind,
    ToolPolicyOperation, UnaskedCall, refusal_without_asking,
};
use bcode_shell_command_analysis_models::{
    ShellAnalysis, ShellAnalysisCompleteness, ShellIncompleteReason, ShellSourceSpan,
};

/// Longest part of a command, in bytes, that a refusal repeats.
const MAX_QUOTED_BYTES: usize = 200;

/// Deny what `result` would ask about, for certain or because it could not be judged.
pub fn instead_of_asking(
    request: &EvaluateToolCallRequest,
    mut result: PolicyEvaluation,
) -> PolicyEvaluation {
    let asks = result.response.decision == AgentDecision::Ask;
    let uncertain = result.response.uncertain;
    result.response.never_asks = true;
    if !asks && !uncertain {
        return result;
    }
    let why = why(request, &result);
    let call = if result.asks_for_tool {
        UnaskedCall::Unavailable
    } else {
        UnaskedCall::ThisForm
    };
    let response = &mut result.response;
    response.decision = AgentDecision::Deny;
    response.reason = Some(refusal_without_asking(&why, call));
    response.uncertain = false;
    response.would_ask = asks && !uncertain;
    response.resources.clear();
    response.remember_options.clear();
    if let Some(shell) = &mut response.shell {
        shell.aggregate_decision = AgentDecision::Deny;
        shell.remember_patterns.clear();
    }
    result
}

/// Which rule asks, or what could not be judged.
fn why(request: &EvaluateToolCallRequest, result: &PolicyEvaluation) -> String {
    if let Some(shell) = &result.response.shell {
        return shell_why(shell);
    }
    let mut why = result.response.reason.clone().unwrap_or_else(|| {
        format!(
            "{} agent asks before {}",
            request.agent_id, request.tool_name
        )
    });
    if result.response.uncertain {
        if let Some(detail) = analysis_gap(&request.operation) {
            why = format!("{why}: {detail}");
        }
    } else if let Some(rule) = &result.matched_rule {
        why = format!("{why} (rule `{rule}`)");
    }
    why
}

fn shell_why(shell: &ShellPolicyDiagnostic) -> String {
    let subject = quoted(&shell.subject);
    if shell.subject_kind == ShellPolicySubjectKind::Redirection {
        return format!("a path rule asks before the shell redirection to or from {subject}");
    }
    let rule = &shell.matched_rule;
    let action = match shell.rule_action {
        Some(AgentDecision::Deny) => "denies",
        _ => "asks",
    };
    if shell.match_certainty.as_deref() == Some("possible") {
        format!(
            "the rule `{rule}`, which {action}, may match {subject}; some of its words are known \
             only when it runs"
        )
    } else {
        format!("the rule `{rule}` {action} before {subject}")
    }
}

/// What the shell analysis could not judge about a command.
fn analysis_gap(operation: &ToolPolicyOperation) -> Option<String> {
    let ToolPolicyOperation::Command {
        analysis,
        analysis_error,
        ..
    } = operation
    else {
        return None;
    };
    if let Some(error) = analysis_error {
        return Some(error.message.clone());
    }
    let analysis = analysis.as_ref()?;
    let ShellAnalysisCompleteness::Incomplete { reasons } = &analysis.completeness else {
        return None;
    };
    let reasons = reasons
        .iter()
        .take(3)
        .map(|reason| incomplete(analysis, reason))
        .collect::<Vec<_>>();
    (!reasons.is_empty()).then(|| reasons.join("; "))
}

fn incomplete(analysis: &ShellAnalysis, reason: &ShellIncompleteReason) -> String {
    match reason {
        ShellIncompleteReason::DynamicExecutable { span } => format!(
            "which program runs is known only when it runs{}",
            at(analysis, Some(*span))
        ),
        ShellIncompleteReason::DynamicShellSource { span } => format!(
            "it runs shell source that is known only when it runs{}",
            at(analysis, Some(*span))
        ),
        ShellIncompleteReason::UnsupportedConstruct { construct, span } => {
            format!("unsupported syntax, {construct}{}", at(analysis, *span))
        }
        ShellIncompleteReason::LimitExceeded { limit, maximum } => {
            format!("it exceeds the limit of {maximum} for {limit:?}")
        }
        _ => "it uses syntax that cannot be checked".to_owned(),
    }
}

fn at(analysis: &ShellAnalysis, span: Option<ShellSourceSpan>) -> String {
    span.and_then(|span| analysis.source.get(span.start as usize..span.end as usize))
        .filter(|source| !source.trim().is_empty())
        .map_or_else(String::new, |source| format!(", at {}", quoted(source)))
}

fn quoted(source: &str) -> String {
    let source = source.trim();
    let mut end = source.len().min(MAX_QUOTED_BYTES);
    while !source.is_char_boundary(end) {
        end -= 1;
    }
    let ellipsis = if end < source.len() { "..." } else { "" };
    format!("`{}{ellipsis}`", &source[..end])
}
