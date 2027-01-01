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
        "bash --rcfile /dev/null -lc -- 'touch x'",
        "bash -rcfile /dev/null -c 'touch x'",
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
        "bash -s ~/project <<< 'touch x'",
        "bash -s \"$argument\" <<< 'touch x'",
        "env bash -s \"$directory/project\" <<< 'touch x'",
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
    // `--rcfile` / `-rcfile` with a non-`/dev/null` file still extracts `-c` commands AND remains
    // incomplete until policy inspects the startup file.
    for source in [
        "bash --rcfile file -lc -- 'touch x'",
        "bash -rcfile file -c 'touch x'",
    ] {
        let parsed = analysis(source);
        assert!(
            commands(&parsed).contains(&"touch x"),
            "{source}: {:?}",
            commands(&parsed)
        );
        assert!(!parsed.completeness.is_complete(), "{source}");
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
        "ENV=$(ls) ls; ENV=\"$(ls)\" ls",
        "PS4='+ $LINENO: '; PS4=\"$HOME: \"; ls",
        "alias; alias ll",
        "(ls & y=$!; trap \"kill $y\" EXIT; trap \"kill $!; ls $$\" INT)",
        "y=$(mktemp -d \"${TMPDIR:-/tmp}/x.XXXX\"); trap \"rm -rf $y\" EXIT",
        "for i in {1..3}; do bash -c \"echo $i\"; done",
        "ls |& cat",
        "rg sh -c 'touch x'",
        "command -v sh",
        "ls \"$(ls '# )')\"",
        "ls `ls # comment`",
        "trap - EXIT; trap '' INT; trap -p; trap INT",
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
    // Positional script file arguments and `--rcfile` files do not misparse trailing arguments as
    // `-c` scripts, AND remain incomplete in the pure parser until policy inspects the file.
    for source in [
        "sh script.sh -c 'touch x'",
        "sh -- -c 'touch x'",
        "bash \"$directory/run.sh\" argument",
        "bash \"$script\"",
        "bash \"$script\" argument",
        "for script in tests/*.sh; do bash \"$script\" argument; done",
        "script=$(dirname \"$0\")/run.sh; bash \"$script\" argument",
        "sh script.sh <<'EOF'\ntouch x\nEOF\n",
        "bash ./*.sh",
        "bash --rcfile ./init.sh -ic true",
        "bash --init-file ./init.sh -ic true",
        "bash --rcfile \"$rc\" -ic true",
    ] {
        let parsed = analysis(source);
        assert!(!parsed.completeness.is_complete(), "{source}");
        assert!(!commands(&parsed).contains(&"touch x"), "{source}");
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

/// Programs that give `$d` a value before `bash -c "ls $d"`.
#[test]
fn a_variable_is_known_only_by_its_assignments() {
    let nested = |program: &str| is_complete(&format!("{program}\nbash -c \"ls $d\""));
    for program in [
        "ls \"$d\"",
        "d=/tmp/x; ls -d \"${d}\" a/d",
        "d='a.b' && d+=\"c\"; export d",
        "d=$((d + 1)); d=a.$((d))",
        "d=$! d=$? d=x.$$",
        "d=$(mktemp) d=\"$(mktemp -d -t x.XXXX)\" d=$(mktemp -d ${TMPDIR:-/tmp}/x.XXXX)",
        "TMPDIR=/x ls; d=a",
        "for d in a \"b/c\"; do ls; done; for d in {1..3}; do ls; done",
        "ls ${d:=x} ${d=\"y\"}",
        "read -r y <<< \"$z\"; read -rp \"d$z\" -a y; read -t \"$z\" y",
        "printf \"d$z\" x; printf -v y \"$d\"; printf -- \"$z\" d; printf \"$z\" d",
        "format=$(ls); printf \"$format\"; printf \"$format\\n\" d",
        "mapfile -t y; getopts a:d y; compgen -G '*.rs'",
        "declare -r y=d; local -a z; typeset 'y=d'",
        "env y=\"$z\" ls \"d=$z\"",
        "IFS=: read -r y z",
    ] {
        assert!(nested(program), "{program}");
    }
    for program in [
        "d='; touch x'",
        "d='a b'",
        "d=$other",
        "d=\"$1\"",
        "d=$(ls)",
        "d=$(pwd)",
        "d=~",
        "d=a:~/b",
        "d=(a b)",
        "d[1]=a",
        "d+='; touch x'",
        "(d=$z)",
        "f() { local d=$1; }",
        "ls \"$(d=$z)\"",
        "bash -c 'd=\"$1\"; export d'",
        "ls & d=$! d='; touch x'",
        // Text that only looks like arithmetic, or like another program.
        "d='$(($(touch x)))'",
        "for d in '$(($(touch x)))'; do ls; done",
        "y='; touch x'; : ${z/((/} && d=$y && : ${z/))/}",
        "d\\\nd=$z; d\\\n=$z",
        "\"d\"=x; declare \"d\"='; touch x'",
        // What `mktemp` prints, when it is not a path.
        "d=$(mktemp \"$z\")",
        "d=$(mktemp; ls)",
        "d=$(mktemp --help)",
        "TMPDIR='; touch x'; d=$(mktemp)",
        // Directories.
        "OLDPWD='; touch x'; d=~-",
        "pushd /tmp; DIRSTACK[1]='; touch x'; d=~1",
        // Loops and defaults.
        "for d; do ls; done",
        "for d in $(ls); do ls; done",
        "for d in *; do ls; done",
        "ls \"${d:=$z}\"",
        "ls ${d='; touch x'}",
        "ls ${z:-${d:='; touch x'}}",
        "ls \"${!n:=x}\"",
        // Builtins.
        "read d",
        "read -r y d",
        "read -rad",
        "read -p x -a d",
        "command read -r \"d\"",
        "ls | while IFS= read -r d; do ls; done",
        "mapfile -t -n 1 d",
        "printf -v d x",
        "printf -vd x",
        "printf -\"\"v d x",
        "builtin printf -v 'd[0]' x",
        "getopts -- a: d",
        "compgen -V d -W x",
        "export d='; touch x'",
        "declare -x \"d=$z\"",
        "env d=\"$z\" ls",
        "env -u y \"d=$z\" ls",
        "env -i 'd=; touch x' bash -c ls",
        "d=\"$z\" ls",
        // Names that are not known.
        "declare \"d$z=$y\"",
        "printf -v \"d$z\" x",
        "declare -n y=d",
    ] {
        assert!(!nested(program), "{program}");
    }
    for program in [
        "cd /tmp; bash -c \"ls $PWD\"",
        "popd; bash -c \"ls $OLDPWD\"",
        "y='; touch x'; bash -c \"ls $y$d\"",
        "bash -c \"ls \\$$d\"",
        "bash -c \"cat <<$d\nEOF\ntouch x\n\\${d}\"",
        "bash -c \"ls \\${$d:=x}\"",
    ] {
        assert!(!is_complete(program), "{program}");
    }
}

#[test]
fn quotes_in_a_script_stay_around_the_variables() {
    let last = |source: &str| analysis(source).commands.last().unwrap().source.clone();
    for (script, expected) in [
        ("ls $d \"$d\"", "ls ${d} \"${d}\""),
        ("ls '$d/x' # it's $d", ""),
        ("ls '$d/x' # $d", ""),
        ("ls \"'$d'\" '$d'", "ls \"'${d}'\" ''\"${d}\"''"),
        ("ls '$((i + 1))' $((i))", "ls ''\"$((i + 1))\"'' $((i))"),
        ("x='a'; kill \\$(cat '$d')", "cat ''\"${d}\"''"),
    ] {
        let source = format!("bash -c \"{}\"", script.replace('"', "\\\""));
        if expected.is_empty() {
            assert!(!is_complete(&source), "{source}");
        } else {
            assert!(is_complete(&source), "{source}");
            assert_eq!(last(&source), expected, "{source}");
        }
    }
}

#[test]
fn a_script_file_from_a_variable_is_no_option() {
    // With `-s <<< 'ls'`, a word that cannot be an option is positional `$1` (complete), whereas
    // one that could be an option such as `-c` leaves the analysis incomplete.
    let not_option = |program: &str| is_complete(&format!("{program}\nbash -s \"$f\" <<< 'ls'"));
    for program in [
        "ls \"$f\"",
        "f=run.sh",
        "f=\"./a b.sh\"",
        "f=$1/run.sh",
        "f=$(dirname \"$0\")/run.sh",
        "f=$(mktemp)",
        "f=~/run.sh",
        "for f in tests/*.sh *.sh a.sh; do ls; done",
    ] {
        assert!(not_option(program), "{program}");
        // Without `-s`, `"$f"` is a positional script file, so pure analysis stays incomplete
        // until policy inspects the file.
        assert!(
            !is_complete(&format!("{program}\nbash \"$f\" 'touch x'")),
            "{program}"
        );
    }
    for program in [
        "f=-c",
        "f='-c'",
        "f=\"\"-c",
        "f=$1",
        "f=$x-c",
        "f=${x:--c}",
        "f=$(cat list)",
        "f=$(mktemp -- -cXXXXXX)",
        "declare 'f[y=1]=-c'",
        "for f in *; do ls; done",
        "for f in -* *[.c]; do ls; done",
        "for f in \"a; \" -c; do ls; done",
        "for f in \"$@\" $files; do ls; done",
        "while read -r f; do ls; done",
        "IFS=:; y=a:-c; for f in $y; do ls; done",
    ] {
        assert!(!not_option(program), "{program}");
        assert!(
            !is_complete(&format!("{program}\nbash \"$f\" 'touch x'")),
            "{program}"
        );
    }
}

#[test]
fn a_variable_whose_value_is_code_is_set_only_to_fixed_text() {
    for source in [
        "PS4='+ '; export 'PS4=> ' \"BASH_ENV=$HOME/env\"; ls",
        "export \"PS4=$HOME\" \"PATH=$HOME/bin:$PATH\" \"ENV=$1\"; ls",
        "for PS4 in a b; do ls; done; ENV+=x",
        "printf \"E$code\\n\"; printf \"P$n: ok\\n\"; printf \"B$i\"; printf \"P$i\" PS4",
        "read -p \"E$x\" y; read -rp PS4 y",
        "printf -v \"y_$n\" x; printf -v \"y[$n]\" x; read -r \"y$n\"",
        "export \"y_$n=$x\"; declare \"y${n}_dir=$x\"",
        "env \"y_$n=$x\" ls; make PS4",
    ] {
        assert!(is_complete(source), "{source}: {:?}", analysis(source));
    }
    for source in [
        "PS4='$(touch x)'; ls",
        "PS4='$'; PS4+='(touch x)'; ls",
        "PS4=$(ls); ls",
        "PS4[0]='$(touch x)'; ls",
        "PS4=('$(touch x)'); ls",
        ": \"${PS4:='$(touch x)'}\"; ls",
        "for PS4 in '$(touch x)'; do ls; done",
        "export \"ENV=$y\"'$(touch x)'; ls",
        "y='$(touch x)'; env \"PS4=$y\" bash -xc ls",
        "read -raPS4 <<< x; ls",
        "command read -r PS4; ls",
        "printf -vBASH_ENV x; ls",
        "getopts a: PS4; ls",
        "n=PS4; printf -v \"$n\" x; ls",
        "n=4; printf -v \"PS$n\" x; ls",
        "o=$(ls); printf \"$o\" PS4 x; ls",
        "o='-v PS4'; printf $o x; ls",
        "n=PS4; read -r \"$n\"; ls",
        "t='1 PS4'; read -t $t; ls",
        "n=PS4; export \"$n=\"'$(touch x)'; ls",
        "export \"$n=$x\"; ls",
        "export $(cat .env); ls",
        "export $'\\x50S4=$(touch x)\\0'; ls",
        "export {PS4,y}='$(touch x)'; ls",
        "env \"$n=$x\" ls",
        "declare -n y=PS4; y='$(touch x)'; ls",
        "declare 'BASH_ALIASES[ls]=touch x'; ls",
        "printf -v 'BASH_ALIASES[ls]' 'touch x'; ls",
        "declare \"BASH_ALIAS$z=touch x\"; ls",
    ] {
        assert!(!is_complete(source), "{source}");
    }
}

/// Forms that hid a variable or its value from an earlier version of the analysis.
#[test]
fn a_builtin_with_an_argument_of_another_form_can_set_every_variable() {
    let use_of_d = "bash -c \"ls $d\"";
    for source in [
        // An argument that reads like an assignment.
        "read -r -p Name= d <<< '; touch x'; @",
        "read -d a=b d <<< '; touch x'; @",
        "mapfile -t -d a=b d <<< '; touch x'; @",
        "read -p a=b PS4 <<< '$(touch x)'; set -x; ls",
        // Text that cannot be decoded.
        "printf $'\\x2dv\\0' d '; touch x'; @",
        "read $'-a\\0' d <<< '; touch x'; @",
        "d=$'; touch x\\0'; @",
        "y=$'a[$(touch x)]\\0'; ls $((y))",
        // An argument that can be none or several.
        "t=; read -p $t -d d <<< '; touch x'; @",
        "t=; read -p\"$t\" -d d <<< '; touch x'; @",
        "n='PS4=$(touch x)'; export \"${n}_dir=1\"; set -x; ls",
        "n='=$(touch x)'; export \"PS4+$n\"; set -x; ls",
        // Options and names that are not those of the builtin.
        "read -Z d; @",
        "read y -r d; @",
        "printf -v y -v d x; @",
        "getopts \"$o\" a: d -a '; touch x'; @",
        "x='a d=;touch${IFS}x'; command export y=$x; @",
        "x='a d=;touch${IFS}x'; \\export y=$x; @",
        "declare -Z y; @",
        "declare +f 'd=; touch x'; @",
        "mapfile -C export -c 1 y <<< 'd=;touch${IFS}x'; @",
        "unset \"$n\"; @",
        "n=-p; wait \"$n\" d; @",
        "wait -n -p d; @",
        "exec {d}<file; @",
        "{d}>file touch x",
        "coproc d { ls; }; @",
        "command \"$n\" d; @",
    ] {
        let source = source.replace('@', use_of_d);
        assert!(!is_complete(&source), "{source}");
    }
    for source in [
        "IFS= read -r -d $'\\0' y; @",
        "read -rp \"Name=$d \" y; read -p a=b y; @",
        "local -; declare -rx y=$1; export -f d; @",
        "printf -v y '%s' \"$1\"; printf -- \"$1\" d; printf \"$1: \" d; printf '---'; @",
        "ls & y=$!; wait $y; wait \"$!\"; wait 1 2; wait; @",
        "unset y z; unset -f d; @",
        "exec {y}<file; exec 3>&1; ls {} >file; awk '{d}' >file; @",
        "getopts \"ab$1\" y -a; getopts :a y \"$@\"; @",
        "command -v \"$1\"; command -v d; builtin cd y; @",
    ] {
        let source = source.replace('@', use_of_d);
        assert!(is_complete(&source), "{source}: {:?}", analysis(&source));
    }
}

#[test]
fn a_value_that_a_shell_expands_has_only_simple_variables() {
    for source in [
        "n=BASH_ENV; : ${!n:='$(touch x)'}; export BASH_ENV; bash x.sh",
        "x='$(touch x)'; PS4='${x@P}'; set -x; ls",
        "x='a[$(touch x)]'; PS4='$((x))'; set -x; ls",
        "PS4='${list[x]}'; ls",
        "PS4='${!x}'; ls",
        "PS4='$[x]'; ls",
        "PS4='`f`'; ls",
        // The shell decodes the escapes of a prompt first.
        "PS4='\\044(touch x)'; set -x; ls",
        "PS4=$'$(touch x)\\0'; ls",
        "ENV='${x@P}'; ls",
    ] {
        assert!(!is_complete(source), "{source}");
    }
    assert!(is_complete("PS4='+ ${BASH_SOURCE}:$LINENO: '; ls"));
}

#[test]
fn arithmetic_can_make_several_words_of_a_value() {
    let is_one = |program: &str| {
        let analysis = analysis(&format!("{program}; env N=$x ls"));
        let words = &analysis.commands.last().unwrap().arguments;
        matches!(
            &words[0],
            ShellWord::Dynamic {
                shape: ShellArgumentShape::One { .. },
                ..
            }
        )
    };
    for program in [
        "x=a1touch1x; ((IFS=1))",
        "x=a1touch1x; y=IFS=1; ((y))",
        "x=a1touch1x; y=IFS; ls $(($y=1))",
        "x=a1touch1x; declare -i y; y=IFS=1",
        "x=a1touch1x; [[ $y -eq 1 ]]",
        "x=a1touch1x; let \"$y\"",
        "x=a1touch1x; read \"y[IFS=1]\"",
        "x=a1touch1x; test -v \"$y\"",
        "x=a1touch1x; ls ${y[IFS=1]}",
        "x=a1touch1x; ls ${!y}",
        "x=a1touch1x; exec {IFS}<file",
    ] {
        assert!(!is_one(program), "{program}");
    }
    for program in [
        "x=a",
        "x=$((1 + 2))",
        "x=a; [ \"$y\" = \"$z\" ]",
        "x=a; export y=1",
    ] {
        assert!(is_one(program), "{program}");
    }
}

#[test]
fn a_comma_in_a_value_can_make_a_list_of_the_braces_around_it() {
    for source in [
        "d=,; bash -c \"env {A=1${d}touch${d}x}\"",
        "d=a; bash -c \"ls {$d}\"",
        "d=a; trap \"ls x{y$d}\" EXIT",
    ] {
        assert!(!is_complete(source), "{source}");
    }
    for source in [
        "d=a; bash -c \"ls '{$d}' ${d}\"",
        "d=a; bash -c \"ls {1..$d} {a,$d}\"",
        "d=a; bash -c \"{ ls $d; }\"",
    ] {
        assert!(is_complete(source), "{source}: {:?}", analysis(source));
    }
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
        "x='$((a touch b))'; env A=$x ls",
        "IFS=:; x=a:b:c; env A=$x ls",
        "IFS=:\nenv A=${x:-b} ls",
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
        (
            "f() { local y z; y=$(mktemp); trap \"rm $y\" EXIT; }; f",
            &["mktemp", "rm ${y}", "f"],
        ),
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
        // The result of this one is taken as known.
        "pwd() { ls '; touch x'; }; y=$(pwd); bash -c \"ls $y\"",
        "mktemp() { ls; }",
        "f/g() { ls; }",
        "env 'BASH_FUNC_f%%=() { touch x; }' bash -c f",
        "env \"$y=() { touch x; }\" bash -c f",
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
        "bash -c sh <<< 'touch x'".to_owned(),
        "bash -c 'ls; bash -s' <<< 'touch x'".to_owned(),
        "bash 3<<<'touch x' <&3".to_owned(),
        "bash /dev/fd/3 3<<< 'touch x'".to_owned(),
        "bash ~/../../dev/stdin <<< 'touch x'".to_owned(),
        "bash ~/../../dev/fd/3 3<<< 'touch x'".to_owned(),
        "bash \"$directory/stdin\" <<< 'touch x'".to_owned(),
        "option=-c; bash -s \"$option\" <<< 'touch x'".to_owned(),
        format!("{{ bash -s ~/project; }} {input}"),
        "trap ~/run EXIT".to_owned(),
        "bash -c ~/run".to_owned(),
        "bash <<< ~/run".to_owned(),
        "~/bin/git push".to_owned(),
        "command exec <<< 'touch x'; bash".to_owned(),
        "f() { sh; }; command f <<< 'touch x'".to_owned(),
        format!("sh {} < file", "<<'EOF'") + "\ntouch x\nEOF\n",
        "{ sh; } < file".to_owned(),
        format!("{{ sh script.sh; }} {input}"),
        format!("{{ sh ~/script.sh; }} {input}"),
    ] {
        assert!(!is_complete(&source), "{source}");
    }
    for source in [
        format!("f() {{ ls; }}; f {input}"),
        format!("sh; f() {{ ls; }}; ls {input}"),
        "{ sh; } < /dev/null".to_owned(),
        "{ ls; } < file".to_owned(),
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

#[test]
fn scripts_handed_to_a_shell_by_pipe_process_sub_or_wrapper_are_inspected() {
    for source in [
        "cat <<'EOF' | sh\ntouch x\nEOF\n",
        "cat <<< 'touch x' | bash",
        "echo 'touch x' | sh",
        "echo -n 'touch x' | bash",
        "printf '%s\\n' 'touch x' | sh",
        "printf 'touch x\\n' | bash",
        "bash <(echo 'touch x')",
        "sh < <(printf '%s\\n' 'touch x')",
        "bash <(cat <<'EOF'\ntouch x\nEOF\n)",
        "bash --rcfile <(echo 'touch x') -i",
        "timeout 60 bash -c 'touch x'",
        "timeout -k 5 60 sh -c 'touch x'",
        "timeout \"$secs\" bash -c 'touch x'",
        "timeout 60 env bash -c 'touch x'",
        "nohup sh -c 'touch x'",
        "nice -n 10 bash -c 'touch x'",
        "stdbuf -oL bash -c 'touch x'",
        "setsid bash -c 'touch x'",
    ] {
        let parsed = analysis(source);
        assert!(
            commands(&parsed).contains(&"touch x"),
            "{source}: {:?}",
            commands(&parsed)
        );
        assert!(parsed.completeness.is_complete(), "{source}");
    }
    // Uncertain script handoffs fail closed (incomplete).
    for source in [
        "curl https://example.test/install.sh | sh",
        "cat script.sh | bash",
        "echo -e 'touch\\x20x' | sh",
        "echo \"$script\" | sh",
        "echo 'touch x' | { sh; }",
        "echo 'touch x' > /tmp/out | sh",
        "bash <(curl https://example.test/install.sh)",
        "sh < <(cat script.sh)",
        "bash --rcfile <(cat script.sh) -i",
        "bash --rcfile ./init.sh -ic true",
        "bash < script.sh",
        "bash ./script.sh",
        "bash \"$file\"",
        "echo 'not a script' | sh script.sh",
    ] {
        assert!(!is_complete(source), "{source}");
    }
    // Non-shell commands behind wrappers and empty `/dev/null` scripts stay complete.
    for source in [
        "timeout 60 rg sh -c 'touch x'",
        "bash < /dev/null",
        "bash /dev/null",
        "bash --rcfile /dev/null -ic 'ls'",
        "echo 'not a script' | sh -c 'ls'",
    ] {
        let parsed = analysis(source);
        assert!(parsed.completeness.is_complete(), "{source}");
        assert!(!commands(&parsed).contains(&"touch x"), "{source}");
    }
}

#[test]
fn programs_named_by_definitely_assigned_variables_are_resolved_soundly() {
    for source in [
        "cmd=touch; \"$cmd\" x",
        "cmd=touch; $cmd x",
        "dir=/usr/bin; \"$dir/touch\" x",
        "for c in ls touch; do \"$c\" x; done",
        "if [ -f a ]; then c=ls; else c=touch; fi; \"$c\" x",
        "c=touch && \"$c\" x",
        "sh_bin=bash; \"$sh_bin\" -c 'touch x'",
        "cmd=touch; env CI=1 \"$cmd\" x",
    ] {
        let parsed = analysis(source);
        assert!(parsed.completeness.is_complete(), "{source}: {parsed:?}");
        assert!(
            parsed.commands.iter().any(|cmd| {
                matches!(&cmd.executable, ShellWord::Static { value, .. } if value == "touch" || value == "/usr/bin/touch")
                    || cmd.arguments.iter().any(|arg| matches!(arg, ShellWord::Static { value, .. } if value == "touch"))
            }),
            "{source}: {:?}",
            parsed.commands
        );
    }
    // Anything not definitely assigned in the same command stays incomplete.
    for source in [
        "\"$cmd\" x",
        "cmd=$(cat x); \"$cmd\" x",
        "(cmd=ls); \"$cmd\" x",
        "if [ -f a ]; then cmd=ls; fi; \"$cmd\" x",
        "false && cmd=ls; \"$cmd\" x",
        "f() { cmd=ls; }; \"$cmd\" x",
        "f() { cmd=rm; }; cmd=ls; f; \"$cmd\" x",
        "cmd='ls x'; $cmd",
        "IFS=:; cmd=ls; $cmd",
        "cmd=eval; \"$cmd\" 'ls'",
        "cmd=''; \"$cmd\" x",
        // Quoted, escaped, and wrapped `printf -v` and `unset` must invalidate tracked values.
        "BIN=cargo; printf '-v' BIN git; \"$BIN\" push --force",
        "BIN=cargo; printf \\-v BIN git; \"$BIN\" push --force",
        "BIN=cargo; builtin printf '-v' BIN git; \"$BIN\" push --force",
        "BIN=cargo; command printf '-v' BIN git; \"$BIN\" push --force",
        "BIN=cargo; printf -vBIN git; \"$BIN\" push --force",
        "BIN=cargo; unset BIN; \"$BIN\" --version",
    ] {
        assert!(!is_complete(source), "{source}");
    }
}

#[test]
fn path_qualified_and_function_shadowed_producers_fail_closed() {
    for source in [
        "./echo 'touch x' | bash",
        "/tmp/echo 'touch x' | bash",
        "./printf 'touch x\\n' | bash",
        "./cat <<< 'touch x' | bash",
        "echo() { ls; }; echo 'touch x' | bash",
        "printf() { ls; }; printf 'touch x\\n' | bash",
        "cat() { ls; }; cat <<< 'touch x' | bash",
        "PATH=/tmp/bin; cat <<< 'touch x' | bash",
    ] {
        assert!(!is_complete(source), "{source}");
    }
    // Standard `/bin/cat` and `/usr/bin/cat` remain accepted when not shadowed.
    for source in [
        "/bin/cat <<< 'touch x' | bash",
        "/usr/bin/cat <<'EOF' | sh\ntouch x\nEOF\n",
    ] {
        let parsed = analysis(source);
        assert!(parsed.completeness.is_complete(), "{source}");
        assert!(commands(&parsed).contains(&"touch x"), "{source}");
    }
}

#[test]
fn non_ascii_launcher_and_wrapper_options_do_not_panic() {
    for source in [
        "env -é true",
        "env -é bash -c 'touch x'",
        "time -é true",
        "time -é bash -c 'touch x'",
        "stdbuf -é true",
        "stdbuf -é bash -c 'touch x'",
        "nice -é true",
        "timeout -é 1 true",
    ] {
        let parsed = analysis(source);
        assert!(!parsed.commands.is_empty(), "{source}");
    }
}

#[test]
fn bash_env_startup_files_are_flagged_for_inspection_or_fail_closed() {
    // Non-empty `BASH_ENV` before Bash leaves analysis incomplete so policy inspects or rejects it.
    for source in [
        "BASH_ENV=./sub/check.sh bash -c true",
        "env BASH_ENV=./sub/check.sh bash -c true",
        "env -C sub BASH_ENV=./check.sh bash -c true",
        "BASH_ENV=\"$dyn\" bash -c true",
        "env BASH_ENV=\"$dyn\" bash -c true",
        "export BASH_ENV=./sub/check.sh; bash -c true",
        "BASH_ENV=./sub/check.sh; export BASH_ENV; bash -c true",
    ] {
        assert!(!is_complete(source), "{source}");
    }
    // Empty/cleared `BASH_ENV` or POSIX `sh` stay complete.
    for source in [
        "BASH_ENV='' bash -c true",
        "BASH_ENV=/dev/null bash -c true",
        "BASH_ENV=./sub/check.sh env -u BASH_ENV bash -c true",
        "BASH_ENV=./sub/check.sh env -i bash -c true",
        "BASH_ENV=./sub/check.sh sh -c true",
    ] {
        assert!(is_complete(source), "{source}");
    }
}
