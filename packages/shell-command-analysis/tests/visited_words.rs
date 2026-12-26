#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]

//! Every word that the shell expands is visited, or the analysis is not complete.

use bcode_shell_command_analysis::analyze;
use bcode_shell_command_analysis_models::{
    ShellAnalysis, ShellAnalysisRequest, ShellCommandRelation, ShellRedirectionKind,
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
        "ls \"${y:-'$(touch x)'}\"",
        "ls \"${y:='$(touch x)'}\"",
        "ls \"${y:+'$(touch x)'}\"",
        "ls \"${y:?'$(touch x)'}\"",
        "ls \"${y:-\"'$(touch x)'\"}\"",
        "ls \"${y:-${z:-'$(touch x)'}}\"",
        "ls \"${y#$(touch x)}\"",
        "ls `ls \"\\$(touch x)\"`",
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
fn commands_in_an_array_subscript_are_extracted_and_leave_the_analysis_incomplete() {
    let analysis = analysis("list[$(touch x)]=a");
    assert_eq!(commands(&analysis), ["touch x"]);
    assert!(!analysis.completeness.is_complete());
    // A name in a subscript is evaluated with the value that it has at runtime.
    assert!(!is_complete("list[index]=a; ls"));
    assert!(is_complete("list[12]=a; ls"));
}

#[test]
fn what_is_not_visited_is_not_complete() {
    for source in [
        // Unsupported expansions in words that no command owns.
        "y=$((1 + 1)); ls",
        "y=${z[$(touch x)]}; ls",
        "for item in $((1 + 1)); do ls; done",
        "case $((1 + 1)) in 2) ls;; esac",
        "ls <<EOF\n$((1 + 1))\nEOF\n",
        "ls > \"$((1 + 1))\"",
        // Expansions that the parser reads as text.
        "ls \"${y@P}\"",
        "ls ${y//a/b}",
        "ls \"$\\\n(touch x)\"",
        "ls $\\\n(touch x)",
        "ls <\\\n(touch x)",
        // The parser and the shell can disagree on where these end.
        "ls \"${y:-'}\"; touch x \"'}\"",
        "ls \"$(ls # )\ntouch x)\"",
        "ls <<EOF\nEO\\\nF\ntouch x\nEOF\n",
        "ls <<EOF\ntext\\\nEOF\nls '$(touch x)'\nEOF\n",
        // Scripts that are not fixed, or not in this dialect.
        "sh -c \"$script\"",
        "sh -c \"ls $file\"",
        "sh -c $'touch\\x20x'",
        "sh -c script=$value",
        "sh \"$option\" 'touch x'",
        "bash -o $option -c 'touch x'",
        "bash -c 'touch >(ls)'",
        "sh -c 'if'",
        "zsh -c 'touch x'",
        "fish -c 'touch x'",
        "$'touch' x",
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
                .all(|command| command.source.starts_with("ls")),
            "{source}: {:?}",
            commands(&analysis)
        );
    }
    for source in [
        "sh script.sh -c 'touch x'",
        "bash \"$directory/run.sh\" argument",
        "bash \"$script\"",
        "sh -- -c 'touch x'",
        "rg sh -c 'touch x'",
        "command -v sh",
        "ls \"$(ls '# )')\"",
        "ls `ls # comment`",
    ] {
        assert!(is_complete(source), "{source}");
        assert!(
            !commands(&analysis(source)).contains(&"touch x"),
            "{source}"
        );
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
fn deeply_nested_scripts_and_operands_reach_a_limit() {
    let mut script = "touch x".to_owned();
    for _ in 0..200 {
        script = format!("ls $({script})");
    }
    assert!(!is_complete(&script));
    let mut word = "x".to_owned();
    for _ in 0..200 {
        word = format!("${{y:-{word}}}");
    }
    assert!(!is_complete(&format!("ls {word}")));
}
