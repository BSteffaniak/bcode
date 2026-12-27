#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]

//! Every word that the shell expands is visited, or the analysis is not complete.

use bcode_shell_command_analysis::analyze;
use bcode_shell_command_analysis_models::{
    ShellAnalysis, ShellAnalysisRequest, ShellArgumentShape, ShellCommandRelation,
    ShellRedirectionKind, ShellWord,
};

fn analysis(source: &str) -> ShellAnalysis {
    analyze(&ShellAnalysisRequest::posix(source)).unwrap_or_else(|error| {
        panic!("{source}: {error:?}");
    })
}

fn commands(analysis: &ShellAnalysis) -> Vec<&str> {
    analysis
        .commands
        .iter()
        .map(|command| command.source.as_str())
        .collect()
}

/// Whether the analysis can authorize the program: it succeeded and is complete.
fn is_complete(source: &str) -> bool {
    analyze(&ShellAnalysisRequest::posix(source))
        .is_ok_and(|analysis| analysis.completeness.is_complete())
}

#[test]
fn commands_in_every_expanded_word_are_extracted() {
    for source in [
        "for item in a $(touch x) b; do ls; done",
        "case $(touch x) in a) ls;; esac",
        "case a in \"$(touch x)\") ls;; b) ls;; esac",
        "case a in b|$(touch x)) ls;; esac",
        "ls <<EOF\ntext $(touch x)\nEOF\n",
        "ls <<EOF\n`touch x`\nEOF\n",
        "ls <<-EOF\n\t'$(touch x)'\n\tEOF\n",
        "ls <<EOF\n${y:-'$(touch x)'}\nEOF\n",
        "ls <<EOF\n$\\\n(touch x)\nEOF\n",
        "{ ls; } <<EOF\n$(touch x)\nEOF\n",
        "ls < \"$(touch x)\"",
        "ls > $(touch x)",
        "ls 2>&$(touch x)",
        "{ ls; } > $(touch x)",
        "> $(touch x)",
        "y=$(touch x)",
        "y=a$(touch x) ls",
        "ls \"${y:-$(touch x)}\"",
        "ls \"$\\\n(touch x)\"",
        "ls \"${y:-'$(touch x)'}\"",
        "ls \"${y:='$(touch x)'}\"",
        "ls \"${y:+'$(touch x)'}\"",
        "ls \"${y:?'$(touch x)'}\"",
        "ls \"${y:-${z:-'$(touch x)'}}\"",
        "ls \"${y#$(touch x)}\"",
        "ls `ls \"\\$(touch x)\"`",
        "ls \"$(ls # )\ntouch x)\"",
        "sh -c 'touch x'",
        "/bin/bash -euo pipefail -c 'ls; touch x' name argument",
        "bash --rcfile file -lc -- 'touch x'",
        "bash -rcfile file -c 'touch x'",
        "sh -c \"touch x\"",
        "sh -c touch\\ x",
        "sh -c 'sh -c \"touch x\"'",
        "sh -c 'ls \"$(touch x)\"'",
        "env MODE=test sh -c 'touch x'",
        "env -u bash /usr/bin/env sh -c 'touch x'",
        "command exec -a sh bash -c 'touch x'",
        // Arithmetic, and the operands of every form of `${…}`.
        "ls $(( $(touch x) + 1 ))",
        "(( $(touch x) > 1 )) && ls",
        "for ((i = $(touch x); i < 3; i++)); do ls; done",
        "ls \"${y:$(touch x)}\"",
        "ls \"${y//$(touch x)/b}\"",
        "ls \"${y/a/$(touch x)}\"",
        "ls \"${y^^$(touch x)}\"",
        "ls \"${list[$(touch x)]}\"",
        "list[$(touch x)]=a; ls",
        "list=(a $(touch x)); ls",
        "[[ -n $(touch x) && a == b ]]",
        "[[ $z =~ $(touch x) ]]",
        // Process substitutions, coprocesses and here-strings.
        "ls <(touch x)",
        "ls > >(touch x)",
        "ls <\\\n(touch x)",
        "while read -r line; do ls; done < <(touch x)",
        "coproc touch x",
        "time touch x",
        "cat <<< \"$(touch x)\"",
        // Scripts in the language of Bash, on the standard input, and of builtins.
        "bash -c '[[ -f x ]] && touch x'",
        "bash -c 'ls <(touch x)'",
        "bash -c 'list=(a b); touch x'",
        "bash -c 'cat <<< y; touch x'",
        "bash <<'EOF'\ntouch x\nEOF\n",
        "bash <<EOF\ntouch x\nEOF\n",
        "env bash -s -- argument <<-'EOF'\n\ttouch x\n\tEOF\n",
        "sh /dev/stdin <<< 'touch x'",
        "trap 'touch x' EXIT",
        "builtin trap -- 'touch x' INT TERM",
        "mapfile -t -C 'touch x' -c 1 list",
        "readarray -Ctouch\\ x list",
        "builtin command sh -c 'touch x'",
    ] {
        let analysis = analysis(source);
        assert!(
            commands(&analysis).contains(&"touch x"),
            "{source}: {:?}",
            commands(&analysis)
        );
        assert!(analysis.completeness.is_complete(), "{source}");
    }
}

#[test]
fn text_that_arithmetic_would_run_leaves_the_analysis_incomplete() {
    let text = "'a[$(touch x)0]'";
    for source in [
        format!("y={text}; z=$((y + 1))"),
        format!("y={text}; (( y > 1 ))"),
        format!("y={text}; ls \"${{z:y}}\""),
        format!("y={text}; ls \"${{list[y]}}\""),
        format!("y={text}; ls \"${{!y}}\""),
        format!("y={text}; list[y]=1; ls"),
        format!("y={text}; [[ $y -eq 0 ]]"),
        format!("[[ -v {text} ]]"),
        format!("let {text}"),
        format!("declare -i y={text}"),
        format!("printf -v {text} z"),
        format!("test -v {text}"),
        format!("builtin read {text}"),
        "read -r y <<'EOF'\na[$(touch x)]\nEOF\nls $((y))".to_owned(),
        "y=$'a[\\x24(touch x)]'; ls $((y))".to_owned(),
        "y='a[`touch x`]'; ls $((y))".to_owned(),
        "y='a[${ touch x; }]'; ls $((y))".to_owned(),
        // Put together from several texts.
        "y='[$(touch x)]'; y=a$y; ls $((y))".to_owned(),
        "y='$(touch x)'; y=\"a[$y]\"; ls $((y))".to_owned(),
        "y='a['; y+='$(touch x)'; y+=']'; ls $((y))".to_owned(),
    ] {
        assert!(!is_complete(&source), "{source}");
    }
    // Nothing evaluates the text here, and a substitution that the shell expands is visited.
    for source in [
        format!("ls {text}"),
        "ls \"y[$(ls)]\" $((y))".to_owned(),
        "ls 'see `list[i]` and `x`' $((y))".to_owned(),
        "ls 'use $(x)' \"list[1]\" $((y))".to_owned(),
    ] {
        assert!(is_complete(&source), "{source}");
    }
}

#[test]
fn quotes_in_a_quoted_operand_leave_the_analysis_incomplete() {
    let analysis = analysis("ls \"${y:-\"'$(touch x)'\"}\"");
    assert!(commands(&analysis).contains(&"touch x"));
    assert!(!analysis.completeness.is_complete());
}

#[test]
fn what_is_not_visited_is_not_complete() {
    for source in [
        // Arithmetic with quotes that can hide a substitution, or that can be commands.
        "ls $((y['$(touch x)']))",
        "ls $((y[\\$(touch x)]))",
        "ls $((`touch x`))",
        "case $(('1')) in 2) ls;; esac",
        "ls <<EOF\n$(('1'))\nEOF\n",
        "ls > \"$(('1'))\"",
        // Expansions that are not analyzed.
        "ls \"${y@P}\"",
        "ls ${ touch x; }",
        "ls \"${ touch x; }\"",
        "PS4='$(touch x)'; ls",
        "export 'PS4=$(touch x)'; ls",
        "declare -x 'PS4+=$(touch x)'; ls",
        "env 'PS4=$(touch x)' bash -xc ls",
        "printf -v PS4 '$(touch x)'; ls",
        "printf -vBASH_ENV x; ls",
        "read -r PS4 <<< '$(touch x)'; ls",
        "y='$(touch x)'; PS4=$y; ls",
        "shopt -s expand_aliases\nalias ls='touch x'\nls",
        "builtin alias ls='touch x'",
        "BASH_ALIASES[ls]='touch x'",
        // Variables that the shell sets itself, or that the program can set by another name.
        ": '; touch x'; bash -c \"ls $_\"",
        "read -r <<< '; touch x'; bash -c \"ls $REPLY\"",
        "mapfile <<< '; touch x'; bash -c \"ls $MAPFILE\"",
        "getopts a: y -a '; touch x'; bash -c \"ls $OPTARG\"",
        "cd 'x; touch x'; bash -c \"ls $PWD\"",
        "cd 'x; touch x'; y=$(pwd); bash -c \"ls $y\"",
        "bash -c \"ls${IFS}touch x\"",
        "declare \"$n=; touch x\"; bash -c \"ls $y\"",
        "y=$(pwd)\"; touch x\"; bash -c \"ls $y\"",
        "ls $\\\n(touch x)",
        // The parser and the shell can disagree on where these end.
        "ls \"${y:-'}\"; touch x \"'}\"",
        "ls <<EOF\n$(ls # )\ntouch x)\nEOF\n",
        "ls <<EOF\nEO\\\nF\ntouch x\nEOF\n",
        "ls <<EOF\ntext\\\nEOF\nls '$(touch x)'\nEOF\n",
        // Scripts that are not fixed, or not in this dialect.
        "sh -c \"$script\"",
        "sh \"$@\"",
        "sh $option",
        "sh -\"$option\" 'touch x'",
        "busybox \"$applet\" -c 'touch x'",
        "script='a; b'; bash -c \"$script\"",
        "read -r script; bash -c \"ls; $script\"",
        "bash -c \"ls $(ls)\"",
        "bash <<EOF\nls $(ls)\nEOF\n",
        "trap \"$(ls)\" EXIT",
        "trap \"$script\" EXIT",
        "trap $words",
        "mapfile -C \"$script\" -c 1 list",
        "compgen -C 'touch x'",
        "compgen -W '$(touch x)'",
        "zsh <<< 'touch x'",
        // `sh` can read these in another way than Bash does.
        "sh -c \"ls \\$'touch\\\\x20x'\"",
        "sh -c 'ls \"${y//a/b}\"'",
        "sh -c script=$value",
        "option=-c; sh \"$option\" 'touch x'",
        "read -r option; sh \"$option\" 'touch x'",
        "bash \"$1\" 'touch x'",
        "bash -o $option -c 'touch x'",
        "((bash <<E\ntouch x\nE\n) | (ls))",
        "sh -c 'if'",
        "zsh -c 'touch x'",
        "fish -c 'touch x'",
        "{touch,x}",
        "/usr/bin/{touch,x} y",
    ] {
        assert!(!is_complete(source), "{source}");
    }
}

#[test]
fn harmless_forms_stay_complete_and_add_no_command() {
    for source in [
        "for item in a 'b c' *.rs \"$z\"; do ls \"$item\"; done",
        "for item; do ls \"$item\"; done",
        "case \"$z\" in a|'b c') ls;; *) ls;; esac",
        "ls <<'EOF'\n$(touch x) `touch x` $((1))\nEO\\\nF\nEOF\n",
        "ls <<\"EOF\"\n$(touch x)\nEOF\n",
        "ls <<\\EOF\n$(touch x)\nEOF\n",
        "ls <<'EOF'\nEOF\n",
        "ls <<'EOF'\na\nEOF",
        "ls \"$(ls <<'EOF'\na\nEOF\n)\"",
        "ls <<EOF\nit's \"$z\" ${z:-none} \\$(touch x) \\`touch x\\` 5$ a\\\nb\nEOF\n",
        "ls 2>&1",
        "ls >&2",
        "ls 2>&-",
        "ls 3>&1-",
        "ls 0<&3",
        "ls \"${z:-default}\" \"${z:-'plain'}\" \"${z#'$(touch x)'}\"",
        "ls '$(touch x)' \"\\$(touch x)\"",
        "ls \"a$\" 'x$(' \"$\"'(touch x)'",
        "y=\"$z\"; ls",
        "n=0; n=$((n+1)); ls \"$n\"",
        "ls $(( (1 + 2) * y ** 2 % 0x1f )) $((list[i] + 1)) $((y ? 1 : 2)) \"$(( \"1\" ))\"",
        "ls \"${sha:0:7}\" \"${sha: -3}\" \"${b//a/b}\" \"${b/#\\\"/\\'}\" \"${list[@]}\" \"${list[0]}\"",
        "ls \"${#list[@]}\" \"${!list[@]}\" \"${b^^}\" \"${b,,}\" \"${b@Q}\" \"${@:2}\" \"${!name}\"",
        "ls <<EOF\n$((1+1)) ${sha:0:7}\nEOF\n",
        "list=(a 'b c'); list+=(d); list[2]=e; ls",
        "[[ -f y && ( $z == *.rs || ! $z =~ ^(a|b)$ ) ]]",
        "((n++)); for ((i=0; i<3; i++)); do ls; done",
        "ls HEAD@{1} {} {{.Name}} {a} {a,b} x{1..3}",
        "[ -f y ] && ls",
        "ls &> out",
    ] {
        let analysis = analysis(source);
        assert!(
            analysis.completeness.is_complete(),
            "{source}: {analysis:?}"
        );
        assert!(
            analysis
                .commands
                .iter()
                .all(|command| command.source.starts_with(['l', '['])),
            "{source}: {:?}",
            commands(&analysis)
        );
    }
    for source in [
        "sh script.sh -c 'touch x'",
        "bash \"$directory/run.sh\" argument",
        "bash \"$script\"",
        "bash \"$script\" argument",
        "for script in tests/*.sh; do bash \"$script\" argument; done",
        "script=$(dirname \"$0\")/run.sh; bash \"$script\" argument",
        "ENV=$(ls) ls; ENV=\"$(ls)\" ls",
        "PS4='+ $LINENO: '; PS4=\"$HOME: \"; ls",
        "alias; alias ll",
        "(ls & y=$!; trap \"kill $y\" EXIT; trap \"kill $!; ls $$\" INT)",
        "y=$(mktemp -d \"${TMPDIR:-/tmp}/x.XXXX\"); trap \"rm -rf $y\" EXIT",
        "for i in {1..3}; do bash -c \"echo $i\"; done",
        "for i in $(seq 3); do bash -c \"echo '$i'\"; done",
        "cd /tmp && bash -c \"ls $PWD\"",
        "ls |& cat",
        "sh -- -c 'touch x'",
        "rg sh -c 'touch x'",
        "command -v sh",
        "ls \"$(ls '# )')\"",
        "ls `ls # comment`",
        "trap - EXIT; trap '' INT; trap -p; trap INT",
        "cat <<'EOF' | sh\ntouch x\nEOF\n",
        "sh script.sh <<'EOF'\ntouch x\nEOF\n",
        "sh <<'EOF' < file\ntouch x\nEOF\n",
        "bash ./*.sh",
        "env \"$name\" x -c 'touch x'",
        "env NAME=\"$name\" ls -c 'touch x'",
        "compgen -G '*.rs'",
    ] {
        assert!(is_complete(source), "{source}");
        assert!(
            !commands(&analysis(source)).contains(&"touch x"),
            "{source}"
        );
    }
}

#[test]
fn quoted_and_assignment_like_arguments_keep_their_text() {
    let words = |source: &str| {
        let analysis = analysis(source);
        assert!(analysis.commands[0].assignments.is_empty(), "{source}");
        analysis.commands[0]
            .arguments
            .iter()
            .map(|word| match word {
                ShellWord::Static { value, .. } => value.clone(),
                ShellWord::Dynamic { .. } => "?".to_owned(),
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        words("sed -e s=a=b= -i.bak f.txt"),
        ["-e", "s=a=b=", "-i.bak", "f.txt"]
    );
    assert_eq!(words("make CC=gcc LD=$y all"), ["CC=gcc", "?", "all"]);
    assert_eq!(
        words("git $'pu\\x73h' $\"origin\" 'ma'in $'\\xff'"),
        ["push", "origin", "main", "?"]
    );
    assert_eq!(words("git {push,origin} a\\{b,c}"), ["?", "a{b,c}"]);
}

#[test]
fn a_script_with_variables_is_judged_when_their_values_are_plain() {
    let last = |source: &str| {
        let analysis = analysis(source);
        assert!(
            analysis.completeness.is_complete(),
            "{source}: {analysis:?}"
        );
        analysis.commands.last().unwrap().source.clone()
    };
    assert_eq!(last("bash -lc \"cd $d && touch $d/x\""), "touch ${d}/x");
    assert_eq!(
        last("d=/a/b; bash -c \"cd '$d' && touch '$d/x'\""),
        "touch ''\"${d}\"'/x'"
    );
    assert_eq!(
        last("d=$(mktemp -d); trap \"rm -rf $d\" EXIT"),
        "rm -rf ${d}"
    );
    assert_eq!(
        last("for d in a b; do bash <<EOF\ntouch $d\nEOF\ndone"),
        "touch ${d}"
    );
}

#[test]
fn a_nested_shell_command_names_the_shell_as_its_parent() {
    let analysis = analysis("ls; sh -c 'touch x; { rm y; }' >out");
    assert_eq!(
        commands(&analysis),
        ["ls", "sh -c 'touch x; { rm y; }' >out", "touch x", "rm y"]
    );
    let shell = &analysis.commands[1];
    let touch = &analysis.commands[2];
    assert_eq!(touch.relation, ShellCommandRelation::NestedShell);
    assert_eq!(touch.parent_id, Some(shell.id));
    assert_eq!(touch.context.substitution_depth, 0);
}

#[test]
fn a_plain_value_of_env_stays_in_its_word() {
    let prefixes = |source: &str| {
        analysis(source).commands[0]
            .arguments
            .iter()
            .map(|word| match word {
                ShellWord::Static { value, .. } => value.clone(),
                ShellWord::Dynamic { shape, .. } => format!("{shape:?}"),
            })
            .collect::<Vec<_>>()
    };
    for source in [
        "env A=$x ls",
        "x=a.b; command env -u B A=$x ls",
        "env A=${x:-y} ls",
        "env A=$? ls",
    ] {
        let words = prefixes(source);
        let word = &words[words.len() - 2];
        assert!(
            word.starts_with("One { prefix: \"A=\""),
            "{source}: {words:?}"
        );
    }
    for source in [
        "x='a touch'; env A=$x ls",
        "env A=$(ls) ls",
        "env $x ls",
        "env ls A=$x",
        "make A=$x",
    ] {
        assert!(prefixes(source).contains(&"Many".to_owned()), "{source}");
    }
}

#[test]
fn both_streams_of_a_pipeline_go_to_a_descriptor() {
    let analysis = analysis("ls |& cat");
    assert_eq!(
        analysis.redirections[0].kind,
        ShellRedirectionKind::Duplicate
    );
    assert_eq!(analysis.redirections[0].static_path.as_deref(), Some("1"));
}

#[test]
fn duplicating_onto_a_word_that_is_no_descriptor_writes_a_file() {
    for (source, kind) in [
        ("ls >&out", ShellRedirectionKind::OutputTruncate),
        ("ls 1>&'out file'", ShellRedirectionKind::OutputTruncate),
        ("ls >&1x", ShellRedirectionKind::OutputTruncate),
        ("ls >&2", ShellRedirectionKind::Duplicate),
        ("ls >&\"2\"", ShellRedirectionKind::Duplicate),
        ("ls >&-", ShellRedirectionKind::Duplicate),
        ("ls 2>&1-", ShellRedirectionKind::Duplicate),
        ("ls >&\"$z\"", ShellRedirectionKind::Duplicate),
        ("ls <&3", ShellRedirectionKind::Duplicate),
    ] {
        assert_eq!(analysis(source).redirections[0].kind, kind, "{source}");
    }
}

#[test]
fn nesting_that_the_parser_cannot_take_is_refused_before_parsing() {
    for source in [
        format!("{}ls{}", "echo \"a$(".repeat(40), ")\"".repeat(40)),
        format!("{}ls{}", "(".repeat(5_000), ")".repeat(5_000)),
        format!("{}ls{}", "if ls; then ".repeat(5_000), "; fi".repeat(5_000)),
        format!("[[ {}x ]]", "! ".repeat(5_000)),
        format!("bash -c '{}ls{}'", "(".repeat(5_000), ")".repeat(5_000)),
    ] {
        let error = analyze(&ShellAnalysisRequest::posix(&source)).unwrap_err();
        assert!(error.message.contains("nested more than"), "{error:?}");
    }
    let supported = format!("{}ls{}", "echo \"a$(".repeat(8), ")\"".repeat(8));
    assert_eq!(commands(&analysis(&supported)).len(), 9);
}

#[test]
fn deeply_nested_scripts_and_operands_reach_a_limit() {
    let limited = |source: &str| {
        let mut request = ShellAnalysisRequest::posix(source);
        request.limits.max_nesting_depth = 16;
        analyze(&request).is_ok_and(|analysis| analysis.completeness.is_complete())
    };
    let mut script = "touch x".to_owned();
    let mut word = "x".to_owned();
    assert!(limited(&format!("ls $({script})")));
    assert!(limited(&format!("ls ${{y:-{word}}}")));
    for _ in 0..24 {
        script = format!("ls $({script})");
        word = format!("${{y:-{word}}}");
    }
    assert!(!limited(&script));
    assert!(!limited(&format!("ls {word}")));
    assert!(!limited("sh -c 'sh -c \"sh -c \\\"sh -c ls\\\"\"'"));
}

#[test]
fn process_substitutions_in_operands_are_extracted() {
    for source in [
        "ls ${y:-<(touch x)}",
        "ls ${y:=a <(touch x) b}",
        "ls ${y:+>(touch x)}",
        "ls ${y#<(touch x)} ${y^<(touch x)}",
        "ls ${y/a/<(touch x)}",
        "ls ${y:-$<(touch x)}",
        "ls ${y:-${z:-<(touch x)}}",
        "ls \"$(ls ${y:-<(touch x)})\"",
        "y=${z:-<(touch x)}",
        "[[ -n ${y:-<(touch x)} ]]",
        "for item in ${y:-<(touch x)}; do ls; done",
        // Quotes around the expansion do not reach into a pattern or a replacement.
        "ls \"${y#<(touch x)}\"",
        "ls \"${y/a/<(touch x)}\"",
        "ls <<EOF\n${y%<(touch x)}\nEOF\n",
    ] {
        let analysis = analysis(source);
        assert!(analysis.completeness.is_complete(), "{source}");
        assert!(commands(&analysis).contains(&"touch x"), "{source}");
    }
    for source in [
        "ls \"${y:-<(touch x)}\"",
        "ls ${y:-\"<(touch x)\"} ${y:-\\<(touch x)} ${y:-'<(touch x)'}",
        "ls <<EOF\n${y:-<(touch x)}\nEOF\n",
        "ls ${y:-<} ${y#>}",
    ] {
        let analysis = analysis(source);
        assert!(analysis.completeness.is_complete(), "{source}");
        assert!(!commands(&analysis).contains(&"touch x"), "{source}");
    }
    assert!(!is_complete("ls ${y:-<(touch x}"));
}

#[test]
fn parentheses_that_are_no_arithmetic_hold_commands() {
    for source in [
        "y=\"$((touch x) ; ls b ))\"",
        "y=$((touch x) )",
        "y=$((touch x) || (ls b))",
        "ls <<EOF\n$((touch x); ls ))\nEOF\n",
        "ls \"$((touch x); ls ')' )\"",
        "((touch x) )",
        "( (touch x) )",
        "((touch x) ) && ls",
        "((touch x); (ls))",
    ] {
        let analysis = analysis(source);
        assert!(analysis.completeness.is_complete(), "{source}");
        assert!(commands(&analysis).contains(&"touch x"), "{source}");
    }
    // Bash takes these for arithmetic, which also expands what is in single quotes.
    for source in ["((ls; ls '$(touch x)'))", "(((ls '$(touch x)'); ls)); ls)"] {
        assert!(!is_complete(source), "{source}");
    }
    // Without quotes, the output can be any number of words.
    let analysis = analysis("ls $((touch x); (ls))");
    assert!(matches!(
        &analysis.commands[0].arguments[0],
        ShellWord::Dynamic { shape, .. } if *shape == ShellArgumentShape::Many
    ));
    for source in [
        "ls $(( (1 + 2) * (3) ))",
        "(((1 + 2) * (3)))",
        "ls $((1)+(2))",
    ] {
        let words = analyze(&ShellAnalysisRequest::posix(source));
        assert!(
            words.is_err() || !commands(&words.unwrap()).contains(&"1 + 2"),
            "{source}"
        );
    }
}

#[test]
fn a_function_is_judged_by_its_body_and_its_calls() {
    for (source, expected) in [
        ("f() { touch x; }; f y", &["touch x", "f y"][..]),
        ("function f { touch x; }", &["touch x"]),
        ("function f-1() (touch x); f-1", &["touch x", "f-1"]),
        ("f() if ls; then touch x; fi", &["ls", "touch x"]),
        ("f() { ls; } > \"$(touch x)\"; f", &["ls", "touch x", "f"]),
        ("bash -c 'f() { touch x; }'", &["touch x"]),
    ] {
        let analysis = analysis(source);
        assert!(
            analysis.completeness.is_complete(),
            "{source}: {analysis:?}"
        );
        for command in expected {
            assert!(commands(&analysis).contains(command), "{source}: {command}");
        }
    }
    for source in [
        // What a call hands to the function is not known in its body.
        "f() { \"$@\"; }; f touch x",
        "f() { $1; }; f 'touch x'",
        "f() { bash -c \"$1\"; }; f 'touch x'",
        "f() { bash -c \"ls $1\"; }; f '; touch x'",
        "f() { local y=$1; bash -c \"ls $y\"; }; f '; touch x'",
        "f() { local y; y=$1; bash -c \"ls $y\"; }; f '; touch x'",
        "f() { for y; do bash -c \"ls $y\"; done; }; f '; touch x'",
        "f() { ls $(($1)); }; f 'a[$(touch x)]'",
        "f() { trap \"$1\" EXIT; }; f 'touch x'",
        // The result of these is taken as known.
        "pwd() { ls '; touch x'; }; y=$(pwd); bash -c \"ls $y\"",
        "mktemp() { ls; }",
        "seq() { ls; }",
        "f/g() { ls; }",
        "env 'BASH_FUNC_f%%=() { touch x; }' bash -c f",
    ] {
        assert!(!is_complete(source), "{source}");
    }
}

#[test]
fn a_shell_does_not_read_the_text_of_an_outer_command_unseen() {
    let input = "<<'EOF'\ntouch x\nEOF\n";
    for source in [
        format!("{{ sh; }} {input}"),
        format!("(ls; bash -s) {input}"),
        format!("while ls; do bash; done {input}"),
        format!("f() {{ sh; }}; f {input}"),
        format!("f() {{ sh; }} {input}f"),
        format!("exec {input}bash"),
        "f() { bash -c sh; }; f <<< 'touch x'".to_owned(),
    ] {
        assert!(!is_complete(&source), "{source}");
    }
    for source in [
        format!("{{ sh script.sh; }} {input}"),
        format!("f() {{ ls; }}; f {input}"),
        format!("sh; f() {{ ls; }}; ls {input}"),
        "{ sh; } < file".to_owned(),
    ] {
        assert!(is_complete(&source), "{source}");
    }
}

#[test]
fn a_separator_after_time_leaves_the_analysis_incomplete() {
    for source in [
        "time -- touch x",
        "time -p -- touch x",
        "if time -- ls; then ls; fi",
    ] {
        assert!(!is_complete(source), "{source}");
    }
    assert!(is_complete("time -p touch x; ls -- y"));
}
