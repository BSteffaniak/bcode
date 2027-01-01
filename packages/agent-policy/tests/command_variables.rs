//! How variables before a command take part in ordered command layers.

use bcode_agent_policy::{
    Action, AgentConfig, CommandPolicy, CommandPolicyLayer, PermissionConfig, evaluate_tool_call,
};
use bcode_agent_profile::{AgentDecision, EvaluateToolCallRequest, ToolPolicyOperation};
use bcode_shell_command_analysis_models::ShellAnalysisRequest;
use std::collections::BTreeMap;
use std::path::Path;

fn rules(rules: &[(&str, Action)]) -> BTreeMap<String, Action> {
    rules
        .iter()
        .map(|(pattern, action)| ((*pattern).to_owned(), *action))
        .collect()
}

/// `git rebase` and `git push` are denied first; then everything, then `git push` again.
fn layered() -> AgentConfig {
    let layer = |command: &[(&str, Action)], patterns: &[(&str, Action)]| CommandPolicyLayer {
        command: rules(command),
        command_patterns: rules(patterns),
    };
    AgentConfig {
        permission: PermissionConfig {
            command_policy: Some(CommandPolicy {
                version: 1,
                layers: vec![
                    layer(
                        &[],
                        &[
                            ("git <options>* rebase ...", Action::Deny),
                            ("git <options>* push ...", Action::Deny),
                        ],
                    ),
                    layer(&[("*", Action::Allow)], &[]),
                    layer(&[], &[("git push ...", Action::Deny)]),
                ],
            }),
            ..PermissionConfig::default()
        },
        ..AgentConfig::default()
    }
}

fn decide(config: &AgentConfig, command: &str) -> AgentDecision {
    let analysis =
        bcode_shell_command_analysis::analyze(&ShellAnalysisRequest::posix(command)).unwrap();
    let request = EvaluateToolCallRequest {
        client_profile: None,
        claimed: false,
        session_id: bcode_session_models::SessionId::new(),
        agent_id: "build".to_owned(),
        tool_name: "shell.run".to_owned(),
        operation: ToolPolicyOperation::Command {
            command: Some(command.to_owned()),
            working_directory: None,
            analysis: Some(analysis),
            analysis_error: None,
        },
        aliases: Vec::new(),
        requires_permission: true,
        policy_profile: None,
        cwd: Some("/work".to_owned()),
        authorized_worktree: None,
        effective_config_toml: None,
    };
    evaluate_tool_call(config, &request, Path::new("/work"))
        .response
        .decision
}

#[test]
fn reviewed_variables_leave_the_later_layer_deciding() {
    let config = layered();
    assert_eq!(
        decide(&config, "git rebase --continue"),
        AgentDecision::Allow
    );
    for prefix in [
        "GIT_EDITOR=true",
        "GIT_EDITOR=:",
        "GIT_PAGER=cat CI=1",
        "GIT_TERMINAL_PROMPT=0",
        "PAGER=cat GIT_EDITOR=: NO_COLOR=1",
        "env GIT_EDITOR=true",
        "env CI='true' env GIT_PAGER=cat",
        "CI=1 env GIT_EDITOR=true",
    ] {
        let command = |rest: &str| format!("{prefix} git {rest}");
        assert_eq!(
            decide(&config, &command("rebase --continue")),
            AgentDecision::Allow,
            "{prefix}"
        );
        // The last matching layer denies this one, with and without variables.
        assert_eq!(
            decide(&config, &command("push")),
            AgentDecision::Deny,
            "{prefix}"
        );
    }
}

#[test]
fn every_other_variable_or_value_keeps_the_earlier_restriction() {
    let config = layered();
    for prefix in [
        "PATH=/tmp/x",
        "PATH=1",
        "PATH=",
        "LD_PRELOAD=/tmp/x.so",
        "LD_PRELOAD=1",
        "GIT_SSH_COMMAND='sh -c x'",
        "GIT_EDITOR=vim",
        "GIT_EDITOR='true; x'",
        "GIT_EDITOR=\"$EDITOR\"",
        "GIT_EDITOR=$(which true)",
        "GIT_EDITOR+=true",
        "GIT_CONFIG_COUNT=1",
        "GIT_DIR=1",
        "HOME=1",
        "BASH_ENV=1",
        "RUST_LOG=debug",
        // Other values and spellings of listed names.
        "PAGER=",
        "GIT_PAGER=true",
        "GIT_EDITOR=cat",
        "GIT_EDITOR=1",
        "EDITOR=:",
        "GIT_EDITOR=TRUE",
        "git_editor=true",
        "CI=yes",
        "GIT_TERMINAL_PROMPT=1",
        // Variables that say where a program finds what it runs, whatever their names look like.
        "VIM=1",
        "VIMRUNTIME=1",
        "LESSKEY=1",
        "LESSKEYIN=1",
        "LESSOPEN=cat",
        "OPENSSL_MODULES=1",
        "OPENSSL_ENGINES=1",
        "GIO_EXTRA_MODULES=1",
        "VAGRANT_CWD=1",
        "JULIA_PROJECT=1",
        "MAILCAPS=1",
        "TMP=1",
        "GIT_ASKPASS=true",
        "GIT_SSH_COMMAND=true",
        // Switches that weaken checks or skip steps.
        "GIT_SSL_NO_VERIFY=1",
        "GIT_SSL_NO_VERIFY=true",
        "NODE_TLS_REJECT_UNAUTHORIZED=0",
        "HUSKY=0",
        "CI=1 VIMRUNTIME=1",
        "env CI=1 GIT_SSL_NO_VERIFY=1",
        "GIT_EDITOR=true PATH=/tmp/x",
        "PATH=/tmp/x env GIT_EDITOR=true",
        "env PATH=/tmp/x GIT_EDITOR=true",
    ] {
        assert_eq!(
            decide(&config, &format!("{prefix} git rebase --continue")),
            AgentDecision::Deny,
            "{prefix}"
        );
    }
    // A path or a launcher before the program is judged as it is without variables.
    for command in ["/tmp/git rebase", "command git rebase"] {
        assert_eq!(
            decide(&config, &format!("CI=1 {command}")),
            decide(&config, command)
        );
    }
}

#[test]
fn a_rule_for_the_variables_still_decides() {
    let mut config = layered();
    let policy = config.permission.command_policy.as_mut().unwrap();
    policy.layers.push(CommandPolicyLayer {
        command: rules(&[
            ("CI=1 *", Action::Deny),
            ("RUST_LOG=debug git rebase *", Action::Allow),
            ("git push --dry-run", Action::Allow),
        ]),
        command_patterns: BTreeMap::new(),
    });
    assert_eq!(decide(&config, "CI=1 git status"), AgentDecision::Deny);
    assert_eq!(decide(&config, "CI=true git status"), AgentDecision::Allow);
    // An earlier restriction of the command yields only to a rule that names the command itself.
    for (command, decision) in [
        ("RUST_LOG=debug git rebase --continue", AgentDecision::Deny),
        ("RUST_LOG=debug git push --dry-run", AgentDecision::Allow),
    ] {
        assert_eq!(decide(&layered(), command), AgentDecision::Deny);
        assert_eq!(decide(&config, command), decision, "{command}");
    }
}
