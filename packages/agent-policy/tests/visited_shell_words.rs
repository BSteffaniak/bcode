#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]

//! The plan agent's rules judge every command that a shell program runs, wherever it is written.

use bcode_agent_policy::{
    Action, AgentConfig, CommandPolicy, CommandPolicyLayer, PLAN_AGENT, agent_config,
    default_config, evaluate_tool_call, evaluate_tool_call_with_own_tools,
};
use bcode_agent_profile::{
    AgentDecision, EvaluateToolCallRequest, EvaluateToolCallResponse, ToolPolicyOperation,
};
use bcode_shell_command_analysis::analyze;
use bcode_shell_command_analysis_models::ShellAnalysisRequest;
use std::collections::BTreeMap;
use std::path::Path;

fn request(source: &str) -> EvaluateToolCallRequest {
    let (analysis, analysis_error) = match analyze(&ShellAnalysisRequest::posix(source)) {
        Ok(analysis) => (Some(analysis), None),
        Err(error) => (None, Some(error)),
    };
    EvaluateToolCallRequest {
        client_profile: None,
        claimed: false,
        session_id: bcode_session_models::SessionId::new(),
        agent_id: PLAN_AGENT.to_owned(),
        tool_name: "shell.run".to_owned(),
        operation: ToolPolicyOperation::Command {
            command: Some(source.to_owned()),
            working_directory: None,
            analysis,
            analysis_error,
        },
        aliases: vec!["command".to_owned()],
        requires_permission: true,
        policy_profile: None,
        cwd: Some("/tmp/project".to_owned()),
        authorized_worktree: None,
        effective_config_toml: None,
    }
}

fn evaluate(config: &AgentConfig, source: &str) -> EvaluateToolCallResponse {
    evaluate_tool_call(config, &request(source), Path::new("/tmp/project")).response
}

fn decision(config: &AgentConfig, source: &str) -> AgentDecision {
    evaluate(config, source).decision
}

fn plan() -> AgentConfig {
    agent_config(&default_config(), PLAN_AGENT)
}

/// The plan agent's rules, and these commands allowed too.
fn plan_with(commands: &[&str]) -> AgentConfig {
    let mut config = plan();
    for command in commands {
        config
            .permission
            .command
            .insert((*command).to_owned(), Action::Allow);
    }
    config
}

/// Every tool that changes files.
const EDITING_TOOLS: [&str; 4] = [
    "filesystem.write",
    "filesystem.edit",
    "filesystem.multi_edit",
    "vim_edit.apply",
];

/// `config` without the file-editing tools, as the plan agent runs.
fn without_writing(mut config: AgentConfig) -> AgentConfig {
    for tool in EDITING_TOOLS {
        config.tools.insert(tool.to_owned(), false);
    }
    config
}

/// An agent that may run everything but `git push`.
fn open() -> AgentConfig {
    let mut config = plan_with(&["*"]);
    config
        .permission
        .command
        .insert("git push *".to_owned(), Action::Deny);
    config
        .permission
        .command
        .insert("git push".to_owned(), Action::Deny);
    config
}

#[test]
fn a_command_that_no_rule_allows_is_denied_in_every_expanded_word() {
    let config = plan_with(&["sh *", "/bin/bash *", "env sh *"]);
    for source in [
        "for item in $(make x); do ls; done",
        "case $(make x) in a) ls;; esac",
        "case a in $(make x)) ls;; esac",
        "ls <<EOF\n$(make x)\nEOF\n",
        "ls <<EOF\n${y:-'$(make x)'}\nEOF\n",
        "{ ls; } <<EOF\n`make x`\nEOF\n",
        "ls < $(make x)",
        "ls 2>&$(make x)",
        "y[$(make x)]=a; ls",
        "y=$(make x); ls",
        "y=${z[$(make x)]}; ls",
        "y=$(( $(make x) )); ls",
        "ls \"${y:-'$(make x)'}\"",
        "sh -c 'make x'",
        "/bin/bash -lc 'ls && make x'",
        "env sh -c 'make x'",
        "sh -c \"$script\"",
        "ls <(make x)",
        "while read -r line; do ls; done < <(make x)",
        "[[ -n $(make x) ]]",
        "(( $(make x) ))",
        "/bin/bash <<'EOF'\nmake x\nEOF\n",
        "[[ -f x ]]",
    ] {
        assert_eq!(decision(&config, source), AgentDecision::Deny, "{source}");
    }
}

#[test]
fn a_denied_command_is_found_in_every_form() {
    let config = open();
    for source in [
        "git push origin main",
        "git {push,origin,main}",
        "{git,push,origin,main}",
        "git $'push' origin main",
        "git $\"push\" origin main",
        "builtin command git push",
        "time git push",
        "time -p git push",
        "\\time -f %e -o out git push",
        "coproc git push",
        "trap 'git push' EXIT",
        "mapfile -C 'git push #' -c 1 list",
        "bash <<'EOF'\ngit push\nEOF",
        "bash <<< 'git push'",
        "bash -c '[[ -f x ]] && git push'",
        "bash \"$@\"",
        "sh $x",
        "busybox \"$x\" -c 'git push'",
        "x='a[$(git push)0]'; y=$((x+1)); ls",
        "let 'a[$(git push)0]'",
        "declare 'a[$(git push)0]=1'",
        "printf -v 'a[$(git push)0]' x",
        "test -v 'a[$(git push)0]'",
        ": '; git push'; bash -c \"echo $_\"",
        "read -r <<< '; git push'; bash -c \"echo $REPLY\"",
        "export 'PS4=$(git push)'; set -x; ls",
        "printf -v PS4 '$(git push)'; set -x; ls",
        "x='a git push'; env NAME=$x make",
        "x=-c; bash \"$x\" 'git push'",
        "d='$(($(git push)))'; bash -c \"echo $d\"",
        "for d in '$(($(git push)))'; do bash -c \"echo $d\"; done",
        "x='$((a git push b))'; env N=$x ls",
        "y='; git push'; : ${x/((/} && d=$y && : ${x/))/} && bash -c \"ls $d\"",
        "OLDPWD='; git push'; d=~-; bash -c \"ls $d\"",
        "pushd /tmp; DIRSTACK[1]='; git push'; d=~1; bash -c \"ls $d\"",
        "d\\\nd='; git push'; bash -c \"ls $dd\"",
        "n=dd; o=-v; printf $o \"${n:1}\" '; git push'; bash -c \"ls $d\"",
        "n=PS4; printf -v \"$n\" '$(git push)'; set -x; ls",
        "read -raPS4 <<< '$(git push)'; set -x; ls",
        "read -r -p Name= d <<< '; git push'; bash -c \"echo $d\"",
        "printf $'\\x2dv\\0' d '; git push'; bash -c \"echo $d\"",
        "n=BASH_ENV; : ${!n:='$(git push)'}; export BASH_ENV; bash x.sh",
        "x='$(git push)'; PS4='${x@P}'; set -x; ls",
        "bash -c sh <<< 'git push'",
        "bash 3<<<'git push' <&3",
        "((IFS=1)); x=a1git1push; env N=$x",
        "d=,; bash -c \"env {A=1${d}git${d}push}\"",
        "IFS=:; x=a:git:push; env N=$x",
        "declare 'BASH_ALIASES[ls]=git push'; ls",
        "bash \"$file\" argument",
        "for file in tests/*.sh; do bash \"$file\" --fast; done",
        "bash ./script.sh",
        "bash --rcfile ./init.sh -ic true",
    ] {
        assert_eq!(decision(&config, source), AgentDecision::Deny, "{source}");
    }
}

#[test]
fn ordinary_shell_forms_are_allowed_where_everything_else_is() {
    let config = open();
    for source in [
        "n=0; n=$((n+1)); echo \"$n\"",
        "until cargo test; do n=$((n+1)); [ \"$n\" -ge 3 ] && break; sleep $((n * 2)); done",
        "echo \"${sha:0:7}\" \"${b//a/b}\" \"${arr[@]}\" \"${x^^}\" \"${x,,}\"",
        "cat <<EOF\n$((1+1)) ${sha:0:7}\nEOF",
        "bash -c '[[ -f x ]] && echo $((1+1))'",
        "bash -lc \"cd $d && ls\"",
        "bash -c 'list=(a b); diff <(ls a) <(ls b) <<< x'",
        "tmp=$(mktemp -d); trap \"rm -rf $tmp\" EXIT",
        "while read -r line; do echo \"$line\"; done < <(git log)",
        "[[ -f x ]]",
        "[ -f x ]",
        "n=1",
        "((n > 1))",
        "echo HEAD@{1} {} {{.Name}} src/{a,b}.rs",
        "make CC=gcc all",
        "sed s/a/b/ \"$file\"",
        "echo $(( $(date +%s) - start ))",
        "cargo test |& tee log",
        "server & pid=$!; trap \"kill $pid\" EXIT",
        "trap \"kill $!\" EXIT",
        "tmp=$(mktemp -d \"${TMPDIR:-/tmp}/x.XXXX\"); trap \"rm -rf $tmp\" EXIT",
        "for i in {1..3}; do bash -c \"echo $i\"; done",
        "env NAME=$x make all",
        "i=0; i=$((i+1)); bash -c \"curl localhost/$i\"",
        "printf \"E$code\\n\"; printf \"P$n: ok\\n\"; printf \"B$i\"; read -p \"E$x\" y",
    ] {
        let response = evaluate(&config, source);
        assert_eq!(
            response.decision,
            AgentDecision::Allow,
            "{source}: {response:?}"
        );
    }
}

#[test]
fn a_refusal_names_the_construct_and_an_accepted_form() {
    let config = open();
    for (source, construct, accepted) in [
        ("mktemp() { ls; }; ls", "shell function", "another name"),
        (
            "export \"$n=$x\"; ls",
            "name is not known",
            "write the name out",
        ),
        (
            "printf -v \"$n\" x",
            "name is not known",
            "write the name out",
        ),
        ("time -- ls", "`--` after `time`", "leave"),
        (
            "env 'BASH_FUNC_f%%=() { ls; }' bash -c f",
            "shell function",
            "in place",
        ),
        ("{ sh; } <<< ls", "here-document", "to the shell itself"),
        ("ls $((y['1']))", "arithmetic", "only numbers, names"),
        ("bash -c \"$(cat x)\"", "shell source", "single quotes"),
        (
            "bash \"$1\" y",
            "shell source",
            "fixed readable script file",
        ),
        ("alias ls=x", "alias", "command itself"),
        ("env A=$(ls) make", "env", "double quotes"),
        ("\"$x\" y", "which program runs", "without variables"),
        ("ls ${y@P}", "@P", "print the value"),
        ("sh -c 'ls \"${y//a/b}\"'", "expansion", "bash -c"),
        ("zsh -c ls", "language", "bash -c"),
        ("ls > \"$x\"", "redirection", "write its path"),
        (
            "y='a[$(ls)]'; ls $((y))",
            "evaluates values",
            "separate calls",
        ),
    ] {
        let response = evaluate(&config, source);
        assert_eq!(response.decision, AgentDecision::Deny, "{source}");
        assert!(response.uncertain, "{source}");
        let reason = response.reason.unwrap();
        assert!(reason.contains(construct), "{source}: {reason}");
        assert!(reason.contains(accepted), "{source}: {reason}");
    }
}

#[test]
fn an_analysis_from_another_build_is_refused_by_name() {
    let mut request = request("ls");
    let ToolPolicyOperation::Command {
        analysis: Some(analysis),
        ..
    } = &mut request.operation
    else {
        unreachable!();
    };
    analysis.schema_version = 3;
    let response = evaluate_tool_call(&open(), &request, Path::new("/tmp/project")).response;
    assert_eq!(response.decision, AgentDecision::Deny);
    assert!(response.uncertain);
    let reason = response.reason.unwrap();
    assert!(
        reason.contains("version 3") && reason.contains("different builds"),
        "{reason}"
    );
}

#[test]
fn the_same_words_are_allowed_with_a_command_that_a_rule_allows() {
    let config = plan_with(&["sh *", "/bin/bash *", "env sh *"]);
    for source in [
        "for item in $(ls x); do ls; done",
        "case $(ls x) in a) ls;; esac",
        "case a in $(ls x)) ls;; esac",
        "ls <<EOF\n$(ls x)\nEOF\n",
        "ls <<EOF\n${y:-'$(ls x)'}\nEOF\n",
        "y=$(ls x); ls",
        "ls \"${y:-'$(ls x)'}\"",
        "sh -c 'ls x'",
        "/bin/bash -lc 'ls && ls x'",
        "env sh -c 'ls x'",
    ] {
        assert_eq!(decision(&config, source), AgentDecision::Allow, "{source}");
    }
}

#[test]
fn harmless_forms_stay_allowed_for_the_plan_agent() {
    for config in [plan(), without_writing(plan())] {
        for source in [
            "for item in a 'b c' *.rs; do ls \"$item\"; done",
            "case \"$z\" in a|b) ls;; *) git status;; esac",
            "ls <<'EOF'\n$(make x) `make x`\nEOF\n",
            "ls <<EOF\nit's \"$z\" ${z:-none}\nEOF\n",
            "cargo test 2>&1",
            "ls >&2",
            "ls 2>&-",
            "ls \"${z:-default}\"",
            "y=a; ls \"$y\"",
        ] {
            assert_eq!(decision(&config, source), AgentDecision::Allow, "{source}");
        }
    }
}

#[test]
fn write_rules_judge_a_file_that_a_descriptor_form_names() {
    let mut config = plan();
    for source in ["ls >&out", "ls 1>&'out'", "sh -c 'ls >&out'"] {
        assert_eq!(decision(&config, source), AgentDecision::Deny, "{source}");
    }
    config
        .permission
        .write
        .insert("out".to_owned(), Action::Allow);
    assert_eq!(decision(&config, "ls >&out"), AgentDecision::Allow);
    assert_eq!(decision(&config, "ls >&other"), AgentDecision::Deny);
    // The word can turn out to be a descriptor or a file.
    let unknown = evaluate(&config, "ls >&\"$z\"");
    assert_eq!(unknown.decision, AgentDecision::Deny);
    assert!(unknown.uncertain);
}

#[test]
fn file_writing_commands_are_denied_without_the_file_writing_tools() {
    let mut open = plan();
    open.permission
        .command
        .insert("*".to_owned(), Action::Allow);
    let base = without_writing(open.clone());
    let mut ordered = base.clone();
    ordered.permission.command_policy = Some(CommandPolicy {
        layers: vec![CommandPolicyLayer {
            command: BTreeMap::from([("*".to_owned(), Action::Allow)]),
            command_patterns: BTreeMap::new(),
        }],
        ..CommandPolicy::default()
    });
    for source in [
        "ls | tee out",
        "touch x",
        "cp a b",
        "mv a b",
        "rm -r a",
        "mkdir a",
        "sed -i s/a/b/ file",
        "/bin/rm a",
        "MODE=test rm a",
        "env MODE=test rm a",
        "command rm a",
        "exec /bin/rm a",
        "sh -c 'rm a'",
        "ls \"$(rm a)\"",
        "for item in a b; do rm \"$item\"; done",
    ] {
        assert_eq!(decision(&open, source), AgentDecision::Allow, "{source}");
        for config in [&base, &ordered] {
            let response = evaluate(config, source);
            assert_eq!(response.decision, AgentDecision::Deny, "{source}");
            assert!(!response.uncertain, "{source}");
            let rule = response.shell.unwrap().matched_rule;
            assert!(rule.contains("filesystem.write"), "{source}: {rule}");
        }
    }
    for source in [
        "ls",
        "sed -n '1,5p' file",
        "rg rm",
        "git status",
        "echo touch x",
        "command -v rm",
    ] {
        assert_eq!(decision(&base, source), AgentDecision::Allow, "{source}");
    }
    // An argument that can turn out to be `-i`.
    let possible = evaluate(&base, "sed s/a/b/ $files");
    assert_eq!(possible.decision, AgentDecision::Deny);
    assert!(possible.uncertain);
}

#[test]
fn the_hard_deny_needs_every_editing_tool_off() {
    let everything = plan_with(&["*"]);
    assert_eq!(decision(&everything, "rm a"), AgentDecision::Allow);
    for tool in EDITING_TOOLS {
        let mut one = without_writing(everything.clone());
        one.tools.insert(tool.to_owned(), true);
        assert_eq!(decision(&one, "rm a"), AgentDecision::Allow, "{tool}");
    }
    // A tool map that does not name them does not offer them.
    let mut omitted = everything;
    omitted.tools.insert("shell.run".to_owned(), true);
    assert_eq!(decision(&omitted, "rm a"), AgentDecision::Deny);
    // The map of the agent counts, not what is left of it for one call.
    let own = BTreeMap::from([("filesystem.edit".to_owned(), true)]);
    let result = evaluate_tool_call_with_own_tools(
        &omitted,
        &own,
        &request("rm a"),
        Path::new("/tmp/project"),
    );
    assert_eq!(result.response.decision, AgentDecision::Allow);
}

#[test]
fn a_rule_that_names_the_command_wins_over_the_hard_deny() {
    let config = without_writing(plan_with(&["*", "tee /tmp/*", "mkdir *", "sed -i *"]));
    for (source, expected) in [
        ("cargo test | tee /tmp/log", AgentDecision::Allow),
        ("cargo test | tee log", AgentDecision::Deny),
        ("mkdir -p /tmp/x", AgentDecision::Allow),
        ("env mkdir a", AgentDecision::Allow),
        ("sh -c 'mkdir a'", AgentDecision::Allow),
        ("sed -i s/a/b/ file", AgentDecision::Allow),
        ("rm a", AgentDecision::Deny),
        ("mkdir a; rm a", AgentDecision::Deny),
    ] {
        assert_eq!(decision(&config, source), expected, "{source}");
    }
    let denied = evaluate(&config, "rm a").reason.unwrap();
    assert!(denied.contains("when a command rule names it"), "{denied}");

    let mut config = without_writing(plan_with(&["*", "sed *"]));
    assert_eq!(decision(&config, "sed -i p file"), AgentDecision::Deny);
    config
        .permission
        .command_patterns
        .insert("rm ...".to_owned(), Action::Ask);
    assert_eq!(decision(&config, "rm a"), AgentDecision::Ask);

    // What a rule denies keeps that rule, and what no rule allows is not allowed.
    let config = without_writing(plan_with(&["rm *"]));
    let denied = evaluate(&config, "touch x");
    assert_eq!(denied.decision, AgentDecision::Deny);
    assert_eq!(denied.shell.unwrap().matched_rule, "*");
    assert_eq!(decision(&config, "make x"), AgentDecision::Deny);
}

#[test]
fn a_nested_command_that_asks_offers_its_own_rule() {
    let mut config = plan_with(&["sh *"]);
    config
        .permission
        .command
        .insert("make *".to_owned(), Action::Ask);
    // The span of `make x` in its script is also that of `ls -la`.
    let response = evaluate(&config, "ls -la; sh -c 'make xy'");
    assert_eq!(response.decision, AgentDecision::Ask);
    assert_eq!(
        response.shell.unwrap().remember_patterns,
        ["make xy", "make *"]
    );
}

#[test]
fn a_denied_command_is_denied_beside_parts_that_are_not_understood() {
    let mut config = open();
    config
        .permission
        .command_patterns
        .insert("git reset ...".to_owned(), Action::Deny);
    for (source, rule) in [
        ("$tool; git push", "git push"),
        ("git push origin; eval \"$script\"", "git push *"),
        ("ls ${y@P} \"$(git push)\"", "git push"),
        ("ls > \"$file\"; git push", "git push"),
        ("env A=$(ls) make; /usr/bin/git push", "git push"),
        (
            "for item in a; do $item; git reset --hard; done",
            "git reset ...",
        ),
        ("bash -c \"$script\"; bash -c 'git push'", "git push"),
    ] {
        let response = evaluate(&config, source);
        assert_eq!(response.decision, AgentDecision::Deny, "{source}");
        assert!(!response.uncertain, "{source}");
        assert_eq!(response.shell.unwrap().matched_rule, rule, "{source}");
        assert!(response.reason.unwrap().contains(rule), "{source}");
    }
    for source in [
        "$tool; ls",
        // It may be another command.
        "$tool; git \"$verb\"",
        "alias git=ls; git push",
        // Nothing of it is known.
        "git push; ls 'open",
    ] {
        let response = evaluate(&config, source);
        assert_eq!(response.decision, AgentDecision::Deny, "{source}");
        assert!(response.uncertain, "{source}");
    }
    // The rule for everything else names no command.
    let response = evaluate(&plan(), "$tool; make x");
    assert!(response.uncertain, "{response:?}");
}

#[test]
fn a_function_needs_an_allow_for_its_body_and_its_name() {
    let config = plan_with(&["f", "f *"]);
    assert_eq!(decision(&config, "f() { ls; }; f a"), AgentDecision::Allow);
    for source in [
        "f() { make x; }; f",
        "f() { ls; }; g",
        "g() { ls; }; g",
        "f() { ls \"$(make x)\"; }; f",
        "f() { ls; } < \"$(make x)\"",
    ] {
        assert_eq!(decision(&config, source), AgentDecision::Deny, "{source}");
    }
    let open = open();
    for source in ["f() { git push; }; f", "f() { git push; }"] {
        let response = evaluate(&open, source);
        assert_eq!(response.decision, AgentDecision::Deny, "{source}");
        assert!(!response.uncertain, "{source}");
    }
    let possible = evaluate(&open, "f() { git \"$1\"; }; f push");
    assert_eq!(possible.decision, AgentDecision::Deny);
    assert!(possible.uncertain);
}

#[test]
fn a_deny_holds_behind_the_options_of_time() {
    let config = open();
    for options in [
        "-af FORMAT",
        "-fFORMAT",
        "-ao out",
        "-apo out",
        "-oout",
        "-vq",
        "--form FORMAT",
        "--format=FORMAT --append",
        "--",
    ] {
        for time in ["/usr/bin/time", "\\time", "command time", "env time"] {
            let source = format!("{time} {options} git push");
            let response = evaluate(&config, &source);
            assert_eq!(response.decision, AgentDecision::Deny, "{source}");
            assert!(!response.uncertain, "{source}: {:?}", response.reason);
            let source = format!("{time} {options} ls");
            assert_eq!(decision(&config, &source), AgentDecision::Allow, "{source}");
        }
    }
    // These only print, and with those the command that runs is not certain.
    for options in ["-V", "--version", "--help"] {
        let source = format!("\\time {options} git push");
        assert_eq!(decision(&config, &source), AgentDecision::Allow, "{source}");
    }
    for options in [
        "-x",
        "-ax",
        "--ver",
        "--append=x",
        "-af \"$format\"",
        "\"$option\"",
    ] {
        let response = evaluate(&config, &format!("\\time {options} ls"));
        assert_eq!(response.decision, AgentDecision::Deny, "{options}");
        assert!(response.uncertain, "{options}");
    }
}
