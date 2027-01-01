//! What an agent is told instead of a question when nobody is there to answer it.

use crate::PolicyEvaluation;
use bcode_agent_profile::{
    AgentDecision, EvaluateToolCallRequest, ShellPolicyDiagnostic, ShellPolicySubjectKind,
    UnaskedCall, refusal_without_asking,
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
    if !result.response.uncertain
        && let Some(rule) = &result.matched_rule
    {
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
             only when it runs; write the subcommand and options as fixed words, or put `--` \
             before dynamic arguments"
        )
    } else {
        format!("the rule `{rule}` {action} before {subject}")
    }
}

/// What the shell analysis could not judge about a command, and how to write it instead.
pub fn analysis_gap(analysis: &ShellAnalysis) -> Option<String> {
    analysis_gap_ignoring(analysis, &std::collections::BTreeSet::new())
}

/// Same as [`analysis_gap`], ignoring `DynamicShellSource` spans that were already resolved by
/// inspecting static files on disk.
pub fn analysis_gap_ignoring(
    analysis: &ShellAnalysis,
    resolved_spans: &std::collections::BTreeSet<(u32, u32)>,
) -> Option<String> {
    let ShellAnalysisCompleteness::Incomplete { reasons } = &analysis.completeness else {
        return None;
    };
    let remaining: Vec<_> = reasons
        .iter()
        .filter(|reason| {
            !matches!(
                reason,
                ShellIncompleteReason::DynamicShellSource { span }
                    if resolved_spans.contains(&(span.start, span.end))
            )
        })
        .collect();
    if remaining.is_empty() && !reasons.is_empty() {
        return None;
    }
    let reasons = remaining
        .into_iter()
        .take(3)
        .map(|reason| incomplete(analysis, reason))
        .collect::<Vec<_>>();
    Some(if reasons.is_empty() {
        "its analysis is incomplete".to_owned()
    } else {
        reasons.join("; ")
    })
}

/// Constructs whose end, or whose effect on the commands after them, is not certain.
const MISREAD: &[&str] = &[
    "alias_definition",
    "comment_in_command_substitution",
    "here_document_in_parentheses",
    "line_continuation_in_here_document",
    "quote_in_parameter_operand",
    "subshells_as_arithmetic",
];

/// Whether the commands that an incomplete analysis did find are commands of the program.
pub fn commands_are_certain(analysis: &ShellAnalysis) -> bool {
    let ShellAnalysisCompleteness::Incomplete { reasons } = &analysis.completeness else {
        return true;
    };
    !reasons.iter().any(|reason| {
        matches!(
            reason,
            ShellIncompleteReason::UnsupportedConstruct { construct, .. }
                if MISREAD.contains(&construct.as_str())
        )
    })
}

fn incomplete(analysis: &ShellAnalysis, reason: &ShellIncompleteReason) -> String {
    match reason {
        ShellIncompleteReason::DynamicExecutable { span } => format!(
            "which program runs is known only when it runs{}; write its name without variables, \
             substitutions or braces, or assign it to a fixed variable in the same command",
            at(analysis, Some(*span))
        ),
        ShellIncompleteReason::DynamicShellSource { span } => format!(
            "it runs shell source that is known only when it runs{}; write commands without `eval` \
             or dynamic `source`, put a script in single quotes and hand values to it as arguments, \
             as in `bash -c 'ls \"$1\"' name \"$value\"`, \
             pipe or here-doc fixed text, \
             or pass a fixed readable script file path",
            at(analysis, Some(*span))
        ),
        ShellIncompleteReason::UnsupportedConstruct { construct, span } => {
            let (name, detail) = construct
                .split_once(": ")
                .map_or((construct.as_str(), None), |(name, detail)| {
                    (name, Some(detail))
                });
            let place = at(analysis, *span);
            match (explain(name), detail) {
                (Some(text), Some(detail)) => format!("{text}{place}: {detail}"),
                (Some(text), None) => format!("{text}{place}"),
                (None, _) => format!("unsupported syntax, {construct}{place}"),
            }
        }
        ShellIncompleteReason::LimitExceeded { limit, maximum } => {
            format!(
                "it exceeds the limit of {maximum} for {limit:?}; split it into several commands"
            )
        }
        _ => "it uses syntax that cannot be checked".to_owned(),
    }
}

/// What a construct that is not analyzed is, and an accepted form in its place.
fn explain(construct: &str) -> Option<&'static str> {
    Some(match construct {
        "function_definition" => {
            "it defines a shell function with an unusual name, or that of `mktemp`; \
             give it another name, of letters, digits and `_`"
        }
        "exported_function" => {
            "it hands a shell function to another program in a variable; write the commands in \
             place"
        }
        "subshells_as_arithmetic" => {
            "it has commands between `((` and `))`, which Bash reads as arithmetic; put a space \
             between the parentheses"
        }
        "script_from_outer_input" => {
            "a shell can read its script from the here-document of a group, a function, `exec` or \
             another shell; \
             give the here-document to the shell itself"
        }
        "time_separator" => "it has `--` after `time`; leave the `--` out",
        "arithmetic" => {
            "an arithmetic expression or a subscript has quotes, backslashes, backquotes or \
             unbalanced parentheses; use only numbers, names, operators and `$(...)` in it"
        }
        "expansion" => {
            "it has an expansion that is not known, such as `${ command; }`, or in the script of \
             `sh` one that only Bash has; use `$(command)`, or `bash -c` for the script"
        }
        "prompt_expansion" => {
            "`${name@P}` expands the value as a prompt, which can run commands; print the value \
             itself"
        }
        "dollar_quotes" => {
            "the script of `sh` has `$'...'` or `$\"...\"`, which not every `sh` knows; use \
             `bash -c`"
        }
        "quote_in_parameter_operand" => {
            "the default value in a `${name:-...}` within double quotes has quotes that shells \
             read differently; set the variable in a command of its own"
        }
        "comment_in_command_substitution" => {
            "a `$(...)` ends in a comment, which hides its `)`; leave the comment out"
        }
        "line_continuation_in_here_document" => {
            "a line of a here-document ends in a backslash; quote the delimiter, as in `<<'EOF'`"
        }
        "here_document_in_parentheses" => {
            "it has a here-document after `((`; put a space between the parentheses"
        }
        "dynamic_bash_env" => {
            "it sets `BASH_ENV` to a startup file that cannot be verified statically; pass a \
             fixed readable file path or unset `BASH_ENV`"
        }
        "substitution_in_expanded_variable" => {
            "it sets a variable whose value the shell expands, such as `PS4` or `BASH_ENV`, to text \
             that is not known or has more than `$name` to expand; assign fixed text"
        }
        "unknown_variable_name" => {
            "it can set a variable whose name is not known, also one that the shell runs as code, \
             such as `PS4`; write the name out, and also the options of a builtin such as `read`, \
             with quotes around its other values, and put `--` before the format of `printf`"
        }
        "descriptor_before_command" => {
            "it has `{name}>file` before the command; put it behind the command"
        }
        "undecodable_quotes" => {
            "it has a `$'...'` with a byte that is no text beside `$`, `[` or a backquote; write \
             the two in separate words"
        }
        "substitution_in_subscript_text" => {
            "it has text such as `name[$(command)]` and evaluates values as arithmetic, which \
             would run the command; do the two in separate calls"
        }
        "alias_definition" => {
            "it defines an alias, which can turn a later command into another one; write the \
             command itself"
        }
        "nested_shell_language" => {
            "it hands a script to a shell whose language is not analyzed; use `bash -c`"
        }
        "nested_shell_script" => {
            "it hands a script to a shell that cannot be read; check the script's syntax or use \
             `bash -c` for Bash syntax"
        }
        _ => return None,
    })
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
