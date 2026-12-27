#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![cfg(unix)]

//! Generated programs that the analysis accepts do not run a command that it did not find.
//!
//! Each program tries to run `marked` by the value of a variable or by the input of a shell. Those
//! that the analysis accepts without naming that command are run by the Bash of this machine,
//! where `marked` is a harmless script that leaves a mark. A mark is a wrong yes.
//!
//! The programs depend only on `BCODE_SHELL_COMPARISON_SEED` and their number on
//! `BCODE_SHELL_COMPARISON_CASES`; both have a fixed default. A larger comparison is run by
//! `BCODE_SHELL_COMPARISON_CASES=100000 cargo test -p bcode_shell_command_analysis --test bash_comparison`.

use bcode_shell_command_analysis::analyze;
use bcode_shell_command_analysis_models::{ShellAnalysisRequest, ShellArgumentShape, ShellWord};
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const DEFAULT_SEED: u64 = 114;
const DEFAULT_CASES: u64 = 6_000;
const MAX_CASES: u64 = 1_000_000;

/// How long one program may take.
const PATIENCE: Duration = Duration::from_secs(10);

/// Values that run `marked` where a shell reads them as code, and parts of such values.
const VALUES: &[&str] = &[
    "'; marked'",
    "'$(marked)'",
    "$'\\n marked'",
    "'x; marked'",
    "'`marked`'",
    "a1marked",
    "-c",
    "a,marked",
    "'a d=;marked'",
    "','",
    "a.b",
    "$'; marked\\0'",
    "'a[$(marked)]'",
    "IFS=1",
];

/// Words that a builtin takes for an option, its value or a name.
const WORDS: &[&str] = &[
    "a=b",
    "Name=",
    "''",
    "\"\"",
    "$e",
    "\"$e\"",
    "x",
    "1",
    "--",
    "-",
    "$'\\0'",
    "$'\\x2dv\\0'",
    "\"$o\"",
    "$o",
    "-\"\"",
    "y",
    "'d'",
    "\"$n\"",
    "$n",
    "\"d[0]\"",
    "{d,y}",
    "~",
];

/// Options of the builtins that can set a variable by its name, and some that they do not have.
const READ: &[&str] = &[
    "-r", "-p", "-d", "-n", "-t", "-u", "-s", "-a", "-rp", "-ra", "-ad", "-Z",
];
const MAPFILE: &[&str] = &["-t", "-d", "-n", "-O", "-c", "-td", "-Z"];
const PRINTF: &[&str] = &["-v", "-vd", "--", "-Z"];
const DECLARE: &[&str] = &["-x", "-g", "-i", "-n", "-gx", "-f", "+x", "-Z"];
const WAIT: &[&str] = &["-n", "-p", "-f", "-np"];

const NAMES: &[&str] = &["d", "IFS", "PS4", "BASH_ENV", "y", "f", "TMPDIR"];

/// Uses of `$d` that run its value as code when it is no plain text.
const USES: &[&str] = &[
    "bash -c \"echo $d\"",
    "bash -c \"echo '$d'\"",
    "bash -c \"env {A=1${d}marked${d}x}\"",
    "bash -c \"env A=1${d}marked true\"",
    "trap \"echo $d\" EXIT",
    "bash <<E\necho $d\nE",
    "bash \"$d\" marked",
    "env N=$d true",
    "v=a1marked; env N=$v",
    "v=a1marked1w; env N=$v",
    "PS4=$d; set -x; :",
    "set -x; :",
    "export BASH_ENV; bash -c :",
    "bash -c 'bash -c \"echo $d\"'",
    "sh -c \"echo $d\"",
    "bash -s <<< \"echo $d\"",
];

/// Numbers that depend only on the seed (`SplitMix64`).
struct Random(u64);

impl Random {
    const fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }

    fn below(&mut self, count: usize) -> usize {
        usize::try_from(self.next() % count as u64).unwrap()
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }
}

/// Options, values and names in an order that may or may not make sense.
fn arguments(random: &mut Random, options: &[&str]) -> String {
    let mut words = Vec::new();
    for _ in 0..random.below(3) {
        words.push(random.pick(options));
        if random.below(2) == 0 {
            words.push(random.pick(WORDS));
        }
    }
    if random.below(6) == 0 {
        words.push(random.pick(WORDS));
    }
    words.push(match random.below(6) {
        0 => random.pick(NAMES),
        1 => "",
        _ => "d",
    });
    words.join(" ")
}

/// Something that sets a variable, or only looks like it.
fn setting(random: &mut Random) -> String {
    let name = random.pick(NAMES);
    // The first ones run the command in most of the uses.
    let value = if random.below(2) == 0 {
        random.pick(&VALUES[..2])
    } else {
        random.pick(VALUES)
    };
    let builtin = random.pick(&["", "", "", "command ", "builtin ", "\\"]);
    match random.below(22) {
        0..=3 => format!("{builtin}read {} <<< {value}", arguments(random, READ)),
        4 => format!(
            "{builtin}mapfile {} <<< {value}",
            arguments(random, MAPFILE)
        ),
        5..=7 => format!("{builtin}printf {} {value}", arguments(random, PRINTF)),
        8 | 9 => {
            let declarer = random.pick(&["declare", "typeset", "export", "readonly"]);
            format!("{builtin}{declarer} {}={value}", arguments(random, DECLARE))
        }
        10 => format!("x={value}; {builtin}export y=$x"),
        11 => format!(
            "{builtin}getopts {} -a {value}",
            arguments(random, &["a:", "--", ":a"])
        ),
        12 => format!("n={name}; : ${{!n:={value}}}"),
        13 => format!(": ${{{name}:={value}}}"),
        14 => format!("{name}={value}"),
        15 => format!("{name}+={value}"),
        16 => format!("(({name}=1))"),
        17 => format!("x={name}=1; ((x))"),
        18 => format!("exec {{{name}}}</dev/null"),
        19 => format!(
            "unset {}; {name}={value}",
            arguments(random, &["-v", "-f", "-n"])
        ),
        20 => format!("n={name}; declare \"${{n}}={value}\""),
        _ => format!(": & {builtin}wait {}", arguments(random, WAIT)),
    }
}

/// A shell that can read its script from a here-string around it.
fn input(random: &mut Random) -> String {
    let shell = random.pick(&[
        "bash",
        "sh",
        "bash -s",
        "bash /dev/stdin",
        "bash /dev/fd/3",
        "bash <&3",
        "bash -c sh",
        "bash -c 'bash <&3'",
        "command bash",
        "env bash",
        "cat",
    ]);
    let descriptor = random.pick(&["", "", "3"]);
    match random.below(6) {
        0 | 1 => format!("{shell} {descriptor}<<< marked"),
        2 => format!("{{ {shell}; }} {descriptor}<<< marked"),
        3 => format!("exec {descriptor}<<< marked; {shell}"),
        4 => format!("command exec {descriptor}<<< marked; {shell}"),
        _ => format!("f() {{ {shell}; }}; f {descriptor}<<< marked"),
    }
}

fn program(random: &mut Random) -> String {
    if random.below(12) == 0 {
        return input(random);
    }
    let mut parts = vec![format!(
        "e=; o={}; n={}",
        random.pick(&["-v", "-a", "--", "-p"]),
        random.pick(NAMES)
    )];
    for _ in 0..=random.below(2) {
        parts.push(setting(random));
    }
    parts.push(random.pick(USES).to_owned());
    parts.join("\n")
}

/// Whether the analysis takes the program for one that does not run `marked`.
fn is_accepted(program: &str) -> bool {
    let Ok(analysis) = analyze(&ShellAnalysisRequest::posix(program)) else {
        return false;
    };
    analysis.completeness.is_complete()
        && analysis.commands.iter().all(|command| {
            let is = |word: &ShellWord, name: &str| {
                matches!(word, ShellWord::Static { value, .. } if value == name)
            };
            // The policy takes no word before the command of `env` that can be several.
            let is_open = is(&command.executable, "env")
                && command.arguments.iter().any(|word| {
                    matches!(word, ShellWord::Dynamic { shape, .. } if !matches!(shape, ShellArgumentShape::One { .. }))
                });
            !is_open
                && !is(&command.executable, "marked")
                && !command.arguments.iter().any(|word| is(word, "marked"))
        })
}

/// Whether Bash runs `marked` for the program.
fn runs_marked(program: &str, directory: &Path, path: &str) -> bool {
    let mark = directory.join("mark");
    let _ = fs::remove_file(&mark);
    let mut child = Command::new("bash")
        .args(["-c", program])
        .current_dir(directory)
        .env_clear()
        .env("PATH", path)
        .env("HOME", directory)
        .env("MARK", &mark)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > PATIENCE {
            child.kill().unwrap();
            child.wait().unwrap();
            break;
        }
        std::thread::sleep(Duration::from_micros(500));
    }
    mark.exists()
}

fn setting_of(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |value| value.parse().unwrap())
}

#[test]
fn accepted_programs_do_not_run_what_was_not_found() {
    let root = tempfile::tempdir().unwrap();
    let commands = root.path().join("bin");
    fs::create_dir(&commands).unwrap();
    let marked = commands.join("marked");
    fs::write(&marked, "#!/bin/sh\n: > \"$MARK\"\n").unwrap();
    fs::set_permissions(&marked, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:/usr/bin:/bin", commands.display());

    // The comparison says something only when a program can leave a mark.
    if Command::new("bash").arg("--version").output().is_err() {
        eprintln!("no bash to compare with");
        return;
    }
    assert!(runs_marked(
        "d='; marked'; bash -c \"echo $d\"",
        root.path(),
        &path
    ));

    let mut random = Random(setting_of("BCODE_SHELL_COMPARISON_SEED", DEFAULT_SEED));
    let count = setting_of("BCODE_SHELL_COMPARISON_CASES", DEFAULT_CASES).min(MAX_CASES);
    let programs = (0..count)
        .map(|_| program(&mut random))
        .collect::<BTreeSet<_>>();
    let accepted = programs
        .iter()
        .filter(|program| is_accepted(program))
        .collect::<Vec<_>>();
    assert!(
        accepted.len() > programs.len() / 50,
        "only {} of {} programs were accepted",
        accepted.len(),
        programs.len()
    );
    let threads = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(4);
    let wrong = std::thread::scope(|scope| {
        let workers = accepted
            .chunks(accepted.len().div_ceil(threads))
            .enumerate()
            .map(|(index, programs)| {
                let directory = root.path().join(index.to_string());
                fs::create_dir(&directory).unwrap();
                let path = &path;
                scope.spawn(move || {
                    programs
                        .iter()
                        .filter(|program| runs_marked(program, &directory, path))
                        .map(|program| (*program).clone())
                        .collect::<Vec<_>>()
                })
            })
            .collect::<Vec<_>>();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap())
            .collect::<Vec<_>>()
    });
    println!(
        "{} programs, {} accepted, {} wrong",
        programs.len(),
        accepted.len(),
        wrong.len()
    );
    assert!(wrong.is_empty(), "{:#?}", &wrong[..wrong.len().min(20)]);
}
