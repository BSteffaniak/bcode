#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]

//! `command` rules match every command that fits their pattern.

use bcode_agent_policy::{
    Action, AgentConfig, PermissionConfig, evaluate_tool_call, glob_matches, preview_tool_call,
};
use bcode_agent_profile::{AgentDecision, EvaluateToolCallRequest, ToolPolicyOperation};
use bcode_shell_command_analysis::analyze;
use bcode_shell_command_analysis_models::ShellAnalysisRequest;
use proptest::prelude::*;
use std::path::Path;

/// Every division of the text, by the definition of a glob: `*` takes no character, or one more.
fn reference(pattern: &[char], value: &[char]) -> bool {
    match (pattern.split_first(), value.split_first()) {
        (None, None) => true,
        (Some(('*', rest)), None) => reference(rest, value),
        (Some(('*', rest)), Some((_, tail))) => reference(rest, value) || reference(pattern, tail),
        (Some((expected, rest)), Some((actual, tail))) => {
            expected == actual && reference(rest, tail)
        }
        _ => false,
    }
}

/// Every string over `alphabet` of up to `length` characters.
fn strings(alphabet: &[char], length: usize) -> Vec<String> {
    let mut all = vec![String::new()];
    let mut start = 0;
    for _ in 0..length {
        let end = all.len();
        for index in start..end {
            for character in alphabet {
                all.push(format!("{}{character}", all[index]));
            }
        }
        start = end;
    }
    all
}

fn assert_like_reference(pattern: &str, value: &str) {
    let pattern_chars = pattern.chars().collect::<Vec<_>>();
    let value_chars = value.chars().collect::<Vec<_>>();
    assert_eq!(
        glob_matches(pattern, value),
        reference(&pattern_chars, &value_chars),
        "{pattern:?} against {value:?}"
    );
}

#[test]
fn every_short_pattern_and_text_matches_like_the_reference() {
    let values = strings(&['a', 'b'], 6);
    for pattern in strings(&['a', 'b', '*'], 5) {
        for value in &values {
            assert_like_reference(&pattern, value);
        }
    }
}

proptest! {
    #[test]
    fn generated_patterns_match_like_the_reference(
        pattern in "[ab é*]{0,9}",
        value in "[ab é]{0,14}",
    ) {
        assert_like_reference(&pattern, &value);
    }

    /// Replacing every star by some text gives a value that the pattern matches.
    #[test]
    fn a_filled_in_pattern_matches(
        parts in prop::collection::vec(("[ab ]{0,3}", "[ab ]{0,5}"), 1..8),
        last in "[ab ]{0,3}",
    ) {
        let mut pattern = String::new();
        let mut value = String::new();
        for (literal, filling) in &parts {
            pattern.push_str(literal);
            pattern.push('*');
            value.push_str(literal);
            value.push_str(filling);
        }
        pattern.push_str(&last);
        value.push_str(&last);
        prop_assert!(glob_matches(&pattern, &value), "{pattern:?} against {value:?}");
    }
}

#[test]
fn long_text_and_many_stars_stay_bounded() {
    // A matcher that tries every division does not finish these.
    let value = "a".repeat(200_000);
    assert!(glob_matches(&"a*".repeat(20_000), &value));
    assert!(!glob_matches(&format!("{}b", "a*".repeat(20_000)), &value));
    assert!(!glob_matches(&format!("{}b*", "*a".repeat(20_000)), &value));
}

fn evaluate(rules: &[(&str, Action)], source: &str) -> AgentDecision {
    let config = AgentConfig {
        permission: PermissionConfig {
            command: rules
                .iter()
                .map(|(pattern, action)| ((*pattern).to_owned(), *action))
                .collect(),
            ..PermissionConfig::default()
        },
        ..AgentConfig::default()
    };
    let analysis = analyze(&ShellAnalysisRequest::posix(source));
    let request = EvaluateToolCallRequest {
        client_profile: None,
        claimed: false,
        session_id: bcode_session_models::SessionId::new(),
        agent_id: "build".to_owned(),
        tool_name: "shell.run".to_owned(),
        operation: ToolPolicyOperation::Command {
            command: Some(source.to_owned()),
            working_directory: None,
            analysis: analysis.as_ref().ok().cloned(),
            analysis_error: analysis.err(),
        },
        aliases: Vec::new(),
        requires_permission: true,
        policy_profile: None,
        cwd: None,
        authorized_worktree: None,
        effective_config_toml: None,
    };
    let decision = evaluate_tool_call(&config, &request, Path::new("/tmp"))
        .response
        .decision;
    assert_eq!(
        preview_tool_call(&config, &request, Path::new("/tmp")).decision,
        decision
    );
    decision
}

#[test]
fn rules_of_every_action_match_when_their_last_part_occurs_twice() {
    const SOURCE: &str = "deploy --force app --force";
    const PATTERN: &str = "deploy *--force";
    for (action, decision) in [
        (Action::Deny, AgentDecision::Deny),
        (Action::Ask, AgentDecision::Ask),
        (Action::Allow, AgentDecision::Allow),
    ] {
        // The catch-all decides otherwise, so only the rule itself gives this decision.
        let fallback = if action == Action::Allow {
            Action::Deny
        } else {
            Action::Allow
        };
        let rules = [("*", fallback), (PATTERN, action)];
        assert_eq!(evaluate(&rules, SOURCE), decision, "{action:?}");
        assert_eq!(
            evaluate(&rules, &format!("deploy status; {SOURCE}")),
            if action == Action::Allow {
                AgentDecision::Deny
            } else {
                decision
            },
            "{action:?} in a program"
        );
    }
}

#[test]
fn a_matching_rule_ranks_the_same_with_an_unknown_argument() {
    // The source text fits both rules, so the more specific one decides, as it does when every
    // argument is fixed.
    let rules = [
        ("*", Action::Deny),
        ("deploy *--force", Action::Deny),
        ("deploy app *--force", Action::Allow),
    ];
    for source in [
        "deploy app --force x --force",
        "deploy app --force \"$x\" --force",
    ] {
        assert_eq!(evaluate(&rules, source), AgentDecision::Allow, "{source}");
    }
    // A rule that the source does not fit can still apply to the unknown value.
    let rules = [("*", Action::Allow), ("deploy *--force", Action::Deny)];
    assert_eq!(evaluate(&rules, "deploy \"$x\""), AgentDecision::Deny);
}
