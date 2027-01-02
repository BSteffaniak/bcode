//! An agent that nobody attends is refused what would ask.

use bcode_agent_policy::{
    Action, AgentConfig, AgentPermissionConfig, PermissionConfig, PolicyEvaluation, agent_config,
    default_config, evaluate_tool_call, refuses_instead_of_asking,
};
use bcode_agent_profile::{AgentDecision, EvaluateToolCallRequest, ToolPolicyOperation};
use bcode_shell_command_analysis_models::ShellAnalysisRequest;
use std::collections::BTreeMap;
use std::path::Path;

fn shell(command: &str) -> ToolPolicyOperation {
    let (analysis, analysis_error) =
        match bcode_shell_command_analysis::analyze(&ShellAnalysisRequest::posix(command)) {
            Ok(analysis) => (Some(analysis), None),
            Err(error) => (None, Some(error)),
        };
    ToolPolicyOperation::Command {
        command: Some(command.to_owned()),
        working_directory: None,
        analysis,
        analysis_error,
    }
}

fn evaluate(config: &AgentConfig, operation: ToolPolicyOperation) -> PolicyEvaluation {
    let request = EvaluateToolCallRequest {
        client_profile: None,
        claimed: false,
        session_id: bcode_session_models::SessionId::new(),
        agent_id: "build".to_owned(),
        tool_name: "test.tool".to_owned(),
        operation,
        aliases: Vec::new(),
        requires_permission: true,
        policy_profile: None,
        cwd: Some("/work".to_owned()),
        authorized_worktree: None,
        effective_config_toml: None,
    };
    evaluate_tool_call(config, &request, Path::new("/work"))
}

fn rules(rules: &[(&str, Action)]) -> BTreeMap<String, Action> {
    rules
        .iter()
        .map(|(pattern, action)| ((*pattern).to_owned(), *action))
        .collect()
}

/// Everything is allowed but `git push`.
fn denying_push() -> AgentConfig {
    AgentConfig {
        permission: PermissionConfig {
            command: rules(&[("*", Action::Allow)]),
            command_patterns: rules(&[("git <options>* push ...", Action::Deny)]),
            ..PermissionConfig::default()
        },
        ..AgentConfig::default()
    }
}

fn unattended(mut config: AgentConfig) -> AgentConfig {
    config.permission.refuse_instead_of_asking = Some(true);
    config
}

fn asking() -> AgentConfig {
    AgentConfig {
        tools: BTreeMap::from([("test.tool".to_owned(), true)]),
        permission: PermissionConfig {
            command: rules(&[
                ("*", Action::Allow),
                ("curl *", Action::Ask),
                ("rm *", Action::Deny),
            ]),
            write: rules(&[("/work/keep/*", Action::Ask), ("/work/no/*", Action::Deny)]),
            external_directory: Action::Ask,
            ..PermissionConfig::default()
        },
        ..AgentConfig::default()
    }
}

#[test]
fn a_question_becomes_a_refusal_that_names_the_rule() {
    let write = |path: &str| ToolPolicyOperation::Write {
        paths: vec![path.to_owned()],
        category: "write".to_owned(),
    };
    for (operation, names) in [
        (
            shell("ls && curl https://x.test"),
            vec!["`curl *`", "curl https://x.test"],
        ),
        (
            write("/work/keep/a"),
            vec!["/work/keep/a", "`/work/keep/*`"],
        ),
        (
            write("/elsewhere/a"),
            vec!["external directory", "/elsewhere/a"],
        ),
        (ToolPolicyOperation::Mutating, vec!["asks before test.tool"]),
        (
            ToolPolicyOperation::Web {
                url: Some("https://x.test/".to_owned()),
            },
            vec!["asks before"],
        ),
    ] {
        let attended = evaluate(&asking(), operation.clone()).response;
        assert_eq!(attended.decision, AgentDecision::Ask, "{operation:?}");
        assert!(!attended.never_asks && !attended.would_ask);

        let refused = evaluate(&unattended(asking()), operation.clone()).response;
        assert_eq!(refused.decision, AgentDecision::Deny);
        assert!(refused.never_asks && refused.would_ask && !refused.uncertain);
        assert_eq!(refused.remember_options, Vec::new());
        let reason = refused.reason.unwrap();
        assert!(reason.contains("nobody is there to answer"), "{reason}");
        let next = if operation == ToolPolicyOperation::Mutating {
            "not available to you in any form"
        } else {
            "Another form"
        };
        assert!(reason.contains(next), "{reason}");
        for name in names {
            assert!(reason.contains(name), "{name}: {reason}");
        }
    }
}

#[test]
fn a_command_that_cannot_be_judged_is_refused_for_certain_and_says_what() {
    let config = denying_push();
    for (command, says) in [
        (
            "tail --pid=$(pgrep -o -f x) -f log | $TOOL",
            "known only when it runs",
        ),
        ("for f in $(ls); do $f; done", "known only when it runs"),
        ("eval \"$SCRIPT\"", "shell source"),
        ("env MODE=$(ls) ls", "double quotes"),
        ("mktemp() { ls; }; mktemp", "shell function"),
        ("printf 'open", "cannot check"),
        ("git $VERB", "`git <options>* push ...`"),
        ("echo x > \"$FILE\"", "the file of a redirection"),
    ] {
        let attended = evaluate(&config, shell(command)).response;
        assert_eq!(attended.decision, AgentDecision::Deny, "{command}");
        assert!(attended.uncertain, "{command}: {:?}", attended.reason);

        let refused = evaluate(&unattended(config.clone()), shell(command)).response;
        assert_eq!(refused.decision, AgentDecision::Deny, "{command}");
        assert!(!refused.uncertain && !refused.would_ask, "{command}");
        // Nothing is left for an interactive caller to turn into a question.
        assert_eq!(refused.interactive_decision(false), AgentDecision::Deny);
        let reason = refused.reason.unwrap();
        assert!(reason.contains("nobody is there to answer"), "{reason}");
        assert!(reason.contains(says), "{command}: {reason}");
    }
}

#[test]
fn refusing_never_allows_and_leaves_allows_and_denials_alone() {
    let mut parts = vec![
        shell("ls"),
        shell("rm x"),
        shell("curl x"),
        shell("$TOOL"),
        ToolPolicyOperation::ReadOnly,
        ToolPolicyOperation::Mutating,
        ToolPolicyOperation::Read {
            paths: vec!["/etc/x".to_owned()],
        },
        ToolPolicyOperation::Write {
            paths: vec!["/work/no/a".to_owned()],
            category: "write".to_owned(),
        },
    ];
    // A question about one part hides no denial of another.
    parts.push(ToolPolicyOperation::Compound {
        operations: vec![ToolPolicyOperation::Mutating, parts[7].clone()],
    });
    for operation in parts {
        let attended = evaluate(&asking(), operation.clone()).response;
        let refused = evaluate(&unattended(asking()), operation.clone()).response;
        assert!(refused.never_asks);
        if attended.decision == AgentDecision::Ask || attended.uncertain {
            assert_eq!(refused.decision, AgentDecision::Deny, "{operation:?}");
        } else {
            assert_eq!(refused.decision, attended.decision, "{operation:?}");
            assert_eq!(refused.reason, attended.reason);
            assert!(!refused.would_ask);
        }
    }
}

#[test]
fn a_long_command_is_shortened_in_the_refusal() {
    let command = format!("curl {}", "é".repeat(4_000));
    let reason = evaluate(&unattended(asking()), shell(&command))
        .response
        .reason;
    assert!(reason.unwrap().len() < 700);
}

#[test]
fn another_form_is_suggested_only_when_it_can_help() {
    let mut config = unattended(asking());
    config
        .permission
        .tools
        .insert("test.tool".to_owned(), Action::Ask);
    let compound = |operations: &[ToolPolicyOperation]| ToolPolicyOperation::Compound {
        operations: operations.to_vec(),
    };
    let tool = ToolPolicyOperation::Mutating;
    for (operation, another_form) in [
        (shell("curl x"), true),
        (shell("$TOOL"), true),
        (tool.clone(), false),
        (ToolPolicyOperation::ReadOnly, false),
        // One question about the tool itself is enough, wherever it stands.
        (compound(&[tool.clone(), shell("curl x")]), false),
        (compound(&[shell("curl x"), tool]), false),
        (compound(&[shell("ls"), shell("curl x")]), true),
    ] {
        let refused = evaluate(&config, operation.clone()).response;
        let reason = refused.reason.unwrap();
        assert_eq!(
            (
                reason.contains("Another form"),
                reason.contains("not available to you in any form")
            ),
            (another_form, !another_form),
            "{operation:?}: {reason}"
        );
    }
}

#[test]
fn plan_follows_build_unless_it_says_otherwise() {
    let agents = |settings: &[(&str, Option<bool>)]| {
        // `plan` always has a section with the built-in rules.
        let mut config: AgentPermissionConfig = default_config();
        for (id, setting) in settings {
            config
                .agent
                .entry((*id).to_owned())
                .or_default()
                .permission
                .refuse_instead_of_asking = *setting;
        }
        config
    };
    for (settings, id, refuses) in [
        (&[][..], "plan", false),
        (&[("build", Some(true))], "build", true),
        (&[("build", Some(true))], "plan", true),
        (
            &[("build", Some(true)), ("plan", Some(false))],
            "plan",
            false,
        ),
        (&[("plan", Some(true))], "plan", true),
        (&[("plan", Some(true))], "build", false),
        // An agent without a section has the rules of `build`; one with its own has its own.
        (&[("build", Some(true))], "other", true),
        (&[("build", Some(true)), ("other", None)], "other", false),
    ] {
        let config = agents(settings);
        assert_eq!(
            refuses_instead_of_asking(&config.agent, id),
            refuses,
            "{settings:?} {id}"
        );
        let resolved = agent_config(&config, id).permission;
        assert_eq!(resolved.refuse_instead_of_asking, refuses.then_some(true));
    }
    // The built-in sections are not needed for `plan` to follow `build`.
    let mut config = agents(&[("build", Some(true))]);
    config.agent.remove("plan");
    assert!(refuses_instead_of_asking(&config.agent, "plan"));
}
