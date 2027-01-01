//! The scripts that a command hands to a shell, as `sh -c '…'` and `trap '…' EXIT` do.

use bcode_shell_command_analysis_models::ShellArgumentShape;

/// Shells that read the POSIX language and not all of what Bash adds to it.
const POSIX_SHELLS: &[&str] = &["sh", "dash", "ash", "ksh", "mksh"];

/// Shells that read what Bash adds as Bash does.
const BASH_SHELLS: &[&str] = &["bash", "rbash"];

/// Shells with a language of their own, whose scripts are not analyzed.
const OTHER_SHELLS: &[&str] = &["zsh", "fish", "csh", "tcsh"];

/// Commands that run the command in their arguments directly (scanned across arguments).
const LAUNCHERS: &[&str] = &["env", "command", "exec", "busybox", "builtin", "time"];

/// Wrapper utilities that run a command at a structured argument position after their own options.
const WRAPPERS: &[&str] = &["timeout", "nohup", "nice", "stdbuf", "setsid"];

/// Builtins that run text among their arguments.
const BUILTINS: &[&str] = &["trap", "mapfile", "readarray", "compgen"];

/// Files that are the standard input.
const STANDARD_INPUT: &[&str] = &["/dev/stdin", "/dev/fd/0", "/proc/self/fd/0"];

/// Whether a script file can be a descriptor, as `/dev/fd/3` is, and so a here-document.
fn is_descriptor(file: &str) -> bool {
    let name = basename(file);
    name == "stdin" || (!name.is_empty() && name.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Whether an unknown script file has the name of a descriptor in a directory that is not known.
fn ends_as_descriptor(file: &ShellArgumentShape) -> bool {
    matches!(file, ShellArgumentShape::One { suffix, .. } if suffix.contains('/') && is_descriptor(suffix))
}

/// Long options, which Bash accepts with one dash or two, that take the next word as a value.
const LONG_OPTIONS_WITH_VALUE: &[&str] = &["rcfile", "init-file"];

/// Long options that stand alone.
const LONG_OPTIONS: &[&str] = &[
    "debug",
    "debugger",
    "dump-po-strings",
    "dump-strings",
    "help",
    "login",
    "noediting",
    "noprofile",
    "norc",
    "posix",
    "pretty-print",
    "protected",
    "restricted",
    "verbose",
    "version",
    "wordexp",
];

/// One word of a command as the program receives it.
pub enum Argument {
    /// The exact value.
    Literal(String),
    /// A process substitution `<(command)` with its index in the command's argument list.
    ProcessSubstitution(usize),
    /// A value that depends on an expansion.
    Unknown(ShellArgumentShape),
}

/// The language of a script.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    /// What `sh` reads.
    Posix,
    /// What Bash reads.
    Bash,
    /// That of the program that the command is in.
    Same,
    /// One that is not analyzed.
    Other,
}

/// Directory change applied by a launcher such as `env -C dir` / `--chdir=dir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvChdir {
    /// Static directory path.
    Static(String),
    /// Dynamic, tilde-prefixed, or empty directory path (must fail closed).
    Dynamic,
}

/// What a command hands to a shell as its program text.
#[derive(Debug, PartialEq, Eq)]
pub enum Script {
    /// A fixed script.
    Fixed(String, Language),
    /// The argument with this index, which is not fixed.
    Argument(usize, Language),
    /// A process substitution argument at this index, whose produced output is the script.
    ProcessSubstitution(usize, Language),
    /// A script file path argument at this index (positional script file or `--rcfile`/`--init-file`).
    File {
        index: usize,
        language: Language,
        /// Whether this argument appeared where the shell still parses options (no `--` yet), so a
        /// dash-led value would be interpreted as an option rather than a script path.
        option_position: bool,
        /// Directory change applied by a launcher such as `env -C dir` before executing the shell.
        chdir: Option<EnvChdir>,
    },
    /// A place for a script that is not known.
    Unknown,
    /// What the shell reads from its standard input.
    Input(Language),
}

/// Whether a command with this name can hand a script to a shell.
pub fn is_relevant(executable: &str) -> bool {
    let name = basename(executable);
    LAUNCHERS.contains(&name)
        || WRAPPERS.contains(&name)
        || BUILTINS.contains(&name)
        || language(name).is_some()
}

/// Find the scripts of a command, also behind a launcher such as `env` or wrapper such as
/// `timeout`, alongside any `env -C`/`--chdir` directory change.
pub fn scripts_with_chdir(
    executable: &str,
    arguments: &[Argument],
) -> (Vec<Script>, Option<EnvChdir>) {
    scripts_from(basename(executable), arguments, 0)
}

fn scripts_from<'a>(
    mut name: &'a str,
    arguments: &'a [Argument],
    mut start: usize,
) -> (Vec<Script>, Option<EnvChdir>) {
    let mut env_chdir: Option<EnvChdir> = None;
    loop {
        let is_wrapper = WRAPPERS.contains(&name);
        if !is_wrapper && !LAUNCHERS.contains(&name) {
            return (
                apply_chdir(script(name, arguments, start), env_chdir.as_ref()),
                env_chdir,
            );
        }
        let command_index = if is_wrapper {
            wrapper_command_index(name, arguments, start)
        } else {
            let Some(target) = launcher_command_index(name, arguments, start) else {
                return (launcher_fallback_scripts(name, arguments, start), env_chdir);
            };
            merge_chdir(&mut env_chdir, target.chdir);
            Some(target.index)
        };
        let Some(command_index) = command_index else {
            return (wrapper_fallback_scripts(arguments, start), env_chdir);
        };
        let Some(command) = arguments.get(command_index) else {
            return (Vec::new(), env_chdir);
        };
        match command {
            Argument::Literal(value) => {
                name = basename(value);
                start = command_index + 1;
            }
            Argument::Unknown(shape) => {
                let include_file = is_wrapper || name == "busybox";
                return (
                    if unknown_command_has_script(shape, arguments, command_index + 1, include_file)
                    {
                        vec![Script::Unknown]
                    } else {
                        Vec::new()
                    },
                    env_chdir,
                );
            }
            Argument::ProcessSubstitution(_) => return (Vec::new(), env_chdir),
        }
    }
}

struct LauncherTarget {
    index: usize,
    chdir: Option<EnvChdir>,
}

fn merge_chdir(current: &mut Option<EnvChdir>, next: Option<EnvChdir>) {
    let Some(next) = next else {
        return;
    };
    match (current.as_mut(), next) {
        (_, EnvChdir::Dynamic) => *current = Some(EnvChdir::Dynamic),
        (Some(EnvChdir::Dynamic), _) => {}
        (_, EnvChdir::Static(dir)) if dir.starts_with('/') => {
            *current = Some(EnvChdir::Static(dir));
        }
        (Some(EnvChdir::Static(base)), EnvChdir::Static(rel)) => {
            *base = format!("{}/{rel}", base.trim_end_matches('/'));
        }
        (None, EnvChdir::Static(dir)) => *current = Some(EnvChdir::Static(dir)),
    }
}

fn apply_chdir(mut scripts: Vec<Script>, chdir: Option<&EnvChdir>) -> Vec<Script> {
    if chdir.is_none() {
        return scripts;
    }
    for item in &mut scripts {
        if let Script::File {
            chdir: file_chdir, ..
        } = item
        {
            *file_chdir = chdir.cloned();
        }
    }
    scripts
}

fn unknown_command_has_script(
    shape: &ShellArgumentShape,
    arguments: &[Argument],
    start: usize,
    include_file: bool,
) -> bool {
    can_be_command(shape)
        && shell_script(Language::Bash, arguments, start)
            .iter()
            .any(|found| {
                matches!(
                    found,
                    Script::Fixed(..) | Script::Argument(..) | Script::ProcessSubstitution(..)
                ) || (include_file && matches!(found, Script::File { .. }))
            })
}

fn launcher_fallback_scripts(name: &str, arguments: &[Argument], start: usize) -> Vec<Script> {
    let mut scripts = Vec::new();
    let include_file = name == "busybox";
    for (index, argument) in arguments.iter().enumerate().skip(start) {
        match argument {
            Argument::Literal(value) => {
                let target = basename(value);
                if !LAUNCHERS.contains(&target) {
                    scripts.extend(scripts_from(target, arguments, index + 1).0);
                }
            }
            Argument::Unknown(shape)
                if unknown_command_has_script(shape, arguments, index + 1, include_file) =>
            {
                scripts.push(Script::Unknown);
            }
            Argument::Unknown(_) | Argument::ProcessSubstitution(_) => {}
        }
    }
    scripts
}

fn wrapper_fallback_scripts(arguments: &[Argument], start: usize) -> Vec<Script> {
    if arguments[start..].iter().enumerate().any(|(offset, arg)| {
        let index = start + offset;
        match arg {
            Argument::Literal(value) => !script(basename(value), arguments, index + 1).is_empty(),
            Argument::Unknown(shape) => {
                can_be_command(shape)
                    && !shell_script(Language::Bash, arguments, index + 1).is_empty()
            }
            Argument::ProcessSubstitution(_) => false,
        }
    }) {
        vec![Script::Unknown]
    } else {
        Vec::new()
    }
}

/// Index of the command launched by a launcher (`env`, `command`, `exec`, `builtin`, `time`,
/// `busybox`), plus any `env -C`/`--chdir` directory change, or `None` when options are dynamic or
/// unrecognized.
fn launcher_command_index(
    launcher: &str,
    arguments: &[Argument],
    start: usize,
) -> Option<LauncherTarget> {
    let mut index = start;
    let mut chdir: Option<EnvChdir> = None;
    while let Some(argument) = arguments.get(index) {
        match argument {
            Argument::Literal(value) => {
                let value = value.as_str();
                if value == "--" {
                    return Some(LauncherTarget {
                        index: index + 1,
                        chdir,
                    });
                }
                if launcher == "env" && !value.starts_with('-') && value.contains('=') {
                    index += 1;
                    continue;
                }
                if !value.starts_with('-') || value == "-" {
                    return Some(LauncherTarget { index, chdir });
                }
                index += 1;
                let mut expects_chdir = false;
                let takes_value = match launcher {
                    "env" => match value {
                        "-u" | "--unset" => true,
                        "-C" | "--chdir" => {
                            expects_chdir = true;
                            true
                        }
                        "-i" | "--ignore-environment" | "-0" | "--null" | "-v" | "--debug" => false,
                        s if s.starts_with("--unset=") || s.starts_with("-u") => false,
                        s if s.starts_with("--chdir=") || s.starts_with("-C") => {
                            let dir = s
                                .strip_prefix("--chdir=")
                                .or_else(|| s.strip_prefix("-C"))
                                .unwrap_or_default();
                            record_env_chdir(&mut chdir, Some(dir));
                            false
                        }
                        _ => return None,
                    },
                    "command" => match value {
                        "-p" => false,
                        // Query-only `command -v`/`-V` does not execute its operands.
                        "-v" | "-V" | "-pv" | "-pV" | "-vp" | "-Vp" => {
                            return Some(LauncherTarget {
                                index: arguments.len(),
                                chdir,
                            });
                        }
                        _ => return None,
                    },
                    "exec" => match value {
                        "-a" => true,
                        "-c" | "-l" | "-cl" | "-lc" => false,
                        _ => return None,
                    },
                    "time" => match value {
                        "-f" | "-o" | "--format" | "--output" => true,
                        "-p" | "-v" | "-a" | "-q" | "--portability" | "--verbose" | "--append"
                        | "--quiet" => false,
                        s if s.starts_with("--format=")
                            || s.starts_with("--output=")
                            || s.starts_with("-f")
                            || s.starts_with("-o") =>
                        {
                            false
                        }
                        _ => return None,
                    },
                    // `builtin` and `busybox` take no value options before the command.
                    _ => return None,
                };
                if takes_value {
                    match arguments.get(index) {
                        Some(Argument::Unknown(shape)) if can_be_several(shape) => return None,
                        Some(Argument::Literal(dir)) if expects_chdir => {
                            record_env_chdir(&mut chdir, Some(dir));
                        }
                        _ if expects_chdir => {
                            record_env_chdir(&mut chdir, None);
                        }
                        _ => {}
                    }
                    index += 1;
                }
            }
            Argument::Unknown(ShellArgumentShape::One { prefix, .. })
                if launcher == "env" && prefix.contains('=') =>
            {
                index += 1;
            }
            Argument::Unknown(shape) if !can_be_option(shape) && !can_be_several(shape) => {
                return Some(LauncherTarget { index, chdir });
            }
            Argument::Unknown(shape) if !can_be_several(shape) && launcher == "busybox" => {
                return Some(LauncherTarget { index, chdir });
            }
            Argument::Unknown(_) | Argument::ProcessSubstitution(_) => return None,
        }
    }
    Some(LauncherTarget { index, chdir })
}

fn record_env_chdir(chdir: &mut Option<EnvChdir>, dir: Option<&str>) {
    let next = dir
        .filter(|d| !d.is_empty() && !d.starts_with('~'))
        .map_or(EnvChdir::Dynamic, |d| EnvChdir::Static(d.to_owned()));
    merge_chdir(chdir, Some(next));
}

/// Index of the launched command after a wrapper utility's options, or `None` if an option was
/// dynamic or unrecognized.
fn wrapper_command_index(wrapper: &str, arguments: &[Argument], start: usize) -> Option<usize> {
    let mut index = start;
    let mut skip_positional = usize::from(wrapper == "timeout");
    while let Some(argument) = arguments.get(index) {
        let value = match argument {
            Argument::Literal(value) => value.as_str(),
            Argument::Unknown(shape)
                if skip_positional > 0 && !can_be_option(shape) && !can_be_several(shape) =>
            {
                // Dynamic duration for `timeout "$secs" bash -c ...`.
                skip_positional -= 1;
                index += 1;
                break;
            }
            _ => return None,
        };
        if value == "--" {
            index += 1;
            break;
        }
        if !value.starts_with('-') || value == "-" {
            break;
        }
        index += 1;
        let takes_value = match wrapper {
            "timeout" => match value {
                "-s" | "-k" | "--signal" | "--kill-after" => true,
                "--preserve-status" | "--foreground" | "-v" | "--verbose" => false,
                s if s.starts_with("--signal=")
                    || s.starts_with("--kill-after=")
                    || s.starts_with("-s")
                    || s.starts_with("-k") =>
                {
                    false
                }
                _ => return None,
            },
            "nice" => match value {
                "-n" | "--adjustment" => true,
                s if s.starts_with("--adjustment=")
                    || s.starts_with("-n")
                    || s[1..].bytes().all(|b| b.is_ascii_digit()) =>
                {
                    false
                }
                _ => return None,
            },
            "stdbuf" => match value {
                "-i" | "-o" | "-e" | "--input" | "--output" | "--error" => true,
                s if s.starts_with("--input=")
                    || s.starts_with("--output=")
                    || s.starts_with("--error=")
                    || s.starts_with("-i")
                    || s.starts_with("-o")
                    || s.starts_with("-e") =>
                {
                    false
                }
                _ => return None,
            },
            "setsid" => match value {
                "-c" | "-f" | "-w" | "--ctty" | "--fork" | "--wait" => false,
                _ => return None,
            },
            // `nohup` accepts no options here; any dash-led arg is unrecognized.
            _ => return None,
        };
        if takes_value {
            if matches!(
                arguments.get(index),
                Some(Argument::Unknown(shape)) if can_be_several(shape)
            ) {
                return None;
            }
            index += 1;
        }
    }
    if skip_positional > 0 {
        match arguments.get(index) {
            Some(Argument::Literal(_)) => index += 1,
            Some(Argument::Unknown(shape)) if !can_be_several(shape) => index += 1,
            _ => return None,
        }
    }
    // GNU getopt may reorder options appearing after a positional argument (e.g.
    // `timeout 60 --foreground bash -c ...`), so treat a dash-led command position as uncertain.
    if matches!(arguments.get(index), Some(Argument::Literal(value)) if value.starts_with('-')) {
        return None;
    }
    Some(index)
}

/// Whether a command runs the command in its arguments.
pub fn is_launcher(executable: &str) -> bool {
    LAUNCHERS.contains(&basename(executable))
}

pub fn basename(value: &str) -> &str {
    value.rsplit('/').next().unwrap_or(value)
}

fn language(shell: &str) -> Option<Language> {
    if POSIX_SHELLS.contains(&shell) {
        Some(Language::Posix)
    } else if BASH_SHELLS.contains(&shell) {
        Some(Language::Bash)
    } else {
        OTHER_SHELLS.contains(&shell).then_some(Language::Other)
    }
}

/// Whether an unknown word can be the name of a shell, and not an assignment or an option.
fn can_be_command(shape: &ShellArgumentShape) -> bool {
    match shape {
        ShellArgumentShape::One { prefix, .. } | ShellArgumentShape::Paths { prefix } => {
            !prefix.contains('=') && !prefix.starts_with('-')
        }
        ShellArgumentShape::Many => true,
    }
}

/// The scripts of the command `name` with the arguments from `start` on.
fn script(name: &str, arguments: &[Argument], start: usize) -> Vec<Script> {
    match name {
        "trap" => trap(arguments, start).into_iter().collect(),
        "mapfile" | "readarray" => callback(arguments, start).into_iter().collect(),
        "compgen" => completion(arguments, start).into_iter().collect(),
        _ => language(name).map_or_default(|lang| shell_script(lang, arguments, start)),
    }
}

/// The script at `index`, in place of the literal text there or of what can become of it.
fn script_at(arguments: &[Argument], index: usize, language: Language) -> Option<Script> {
    match arguments.get(index)? {
        Argument::Literal(script) => Some(Script::Fixed(script.clone(), language)),
        Argument::Unknown(ShellArgumentShape::One { .. }) => {
            Some(Script::Argument(index, language))
        }
        Argument::ProcessSubstitution(_) | Argument::Unknown(_) => Some(Script::Unknown),
    }
}

/// `trap script signal…` runs the script later. One word alone resets that signal.
fn trap(arguments: &[Argument], start: usize) -> Option<Script> {
    let mut index = start;
    match arguments.get(index)? {
        Argument::Literal(option) if matches!(option.as_str(), "-l" | "-p" | "-P") => return None,
        Argument::Literal(option) if option == "--" => index += 1,
        _ => {}
    }
    let alone = index + 1 >= arguments.len();
    match arguments.get(index)? {
        Argument::Unknown(ShellArgumentShape::One { .. }) | Argument::Literal(_) if alone => None,
        Argument::Literal(script) if script.is_empty() || script == "-" => None,
        _ => script_at(arguments, index, Language::Same),
    }
}

/// `mapfile -C script` runs the script with two more words behind it for the lines it reads.
fn callback(arguments: &[Argument], start: usize) -> Option<Script> {
    let mut index = start;
    while let Some(argument) = arguments.get(index) {
        let value = match argument {
            Argument::Literal(value) => value,
            Argument::Unknown(shape) => {
                return (can_be_option(shape) && index + 1 < arguments.len())
                    .then_some(Script::Unknown);
            }
            Argument::ProcessSubstitution(_) => return None,
        };
        let options = value.strip_prefix('-').filter(|options| *options != "-")?;
        index += 1;
        if let Some(position) = options.find(['d', 'n', 'O', 's', 'u', 'C', 'c']) {
            let attached = &options[position + 1..];
            let runs = options[position..].starts_with('C');
            if runs && !attached.is_empty() {
                return Some(Script::Fixed(attached.to_owned(), Language::Same));
            }
            if runs {
                return script_at(arguments, index, Language::Same);
            }
            if attached.is_empty() {
                if matches!(arguments.get(index), Some(Argument::Unknown(shape)) if can_be_several(shape))
                {
                    return Some(Script::Unknown);
                }
                index += 1;
            }
        }
    }
    None
}

/// `compgen` runs the command after `-C` and expands the words after `-W`.
fn completion(arguments: &[Argument], start: usize) -> Option<Script> {
    let has_option = |option: char| {
        arguments[start..].iter().any(|argument| {
            matches!(argument, Argument::Literal(value) if value.starts_with('-') && value.contains(option))
        })
    };
    let expands = arguments[start..].iter().any(|argument| match argument {
        Argument::Literal(value) => crate::literal::has_substitution(value),
        Argument::Unknown(_) | Argument::ProcessSubstitution(_) => true,
    });
    (has_option('C') || (has_option('W') && expands)).then_some(Script::Unknown)
}

fn shell_script(language: Language, arguments: &[Argument], start: usize) -> Vec<Script> {
    let mut index = start;
    let mut command = false;
    let mut input = false;
    let mut found = Vec::new();
    while let Some(argument) = arguments.get(index) {
        let value = match argument {
            Argument::Literal(value) => value.as_str(),
            // The word after `-c` and its options is the script itself.
            Argument::Unknown(_) | Argument::ProcessSubstitution(_) if command => break,
            // An unknown word that could be an option: if alone without `-s`, it may be either a
            // script file or a standalone option, so check it as a script file in option position.
            Argument::Unknown(shape) if can_be_option(shape) => {
                if input || can_be_several(shape) || index + 1 < arguments.len() {
                    found.push(Script::Unknown);
                } else {
                    found.push(Script::File {
                        index,
                        language,
                        option_position: true,
                        chdir: None,
                    });
                }
                return found;
            }
            Argument::Unknown(_) | Argument::ProcessSubstitution(_) => break,
        };
        if matches!(value, "-" | "--") {
            index += 1;
            break;
        }
        let Some(option) = value.strip_prefix(['-', '+']) else {
            break;
        };
        index += 1;
        let long = option.strip_prefix('-').unwrap_or(option);
        let is_rcfile = LONG_OPTIONS_WITH_VALUE.contains(&long);
        let values = if is_rcfile {
            1
        } else if LONG_OPTIONS.contains(&long) || option.starts_with('-') {
            0
        } else {
            command |= option.contains('c');
            input |= option.contains('s');
            option.matches(['o', 'O']).count()
        };
        for _ in 0..values {
            if let Some(arg) = arguments.get(index)
                && matches!(arg, Argument::Unknown(shape) if can_be_several(shape))
            {
                // A value that can be no word or several moves every word after it.
                found.push(Script::Unknown);
                return found;
            }
            if is_rcfile {
                found.push(rcfile_script(arguments.get(index), index, language));
            }
            index += 1;
        }
    }
    if command {
        let main = if language == Language::Other {
            (index < arguments.len()).then_some(Script::Argument(index, language))
        } else {
            script_at(arguments, index, language)
        };
        found.extend(main);
        return found;
    }
    let main = match arguments.get(index) {
        Some(Argument::ProcessSubstitution(ps_index)) if !input => {
            Some(Script::ProcessSubstitution(*ps_index, language))
        }
        Some(Argument::Literal(file))
            if !input && !STANDARD_INPUT.contains(&file.as_str()) && is_descriptor(file) =>
        {
            Some(Script::Unknown)
        }
        Some(Argument::Literal(file)) if !input && !STANDARD_INPUT.contains(&file.as_str()) => {
            Some(Script::File {
                index,
                language,
                option_position: false,
                chdir: None,
            })
        }
        Some(Argument::Unknown(shape)) if !input && ends_as_descriptor(shape) => {
            Some(Script::Unknown)
        }
        Some(Argument::Unknown(_)) if !input => Some(Script::File {
            index,
            language,
            option_position: false,
            chdir: None,
        }),
        _ => Some(Script::Input(language)),
    };
    found.extend(main);
    found
}

fn rcfile_script(argument: Option<&Argument>, index: usize, language: Language) -> Script {
    match argument {
        Some(Argument::ProcessSubstitution(ps_index)) => {
            Script::ProcessSubstitution(*ps_index, language)
        }
        Some(Argument::Literal(file)) if is_descriptor(file) => Script::Unknown,
        Some(Argument::Unknown(shape)) if ends_as_descriptor(shape) => Script::Unknown,
        Some(Argument::Literal(_) | Argument::Unknown(_)) => Script::File {
            index,
            language,
            option_position: false,
            chdir: None,
        },
        None => Script::Unknown,
    }
}

const fn can_be_several(shape: &ShellArgumentShape) -> bool {
    !matches!(shape, ShellArgumentShape::One { .. })
}

/// Whether an unknown word can be an option such as `-c`.
pub fn can_be_option(shape: &ShellArgumentShape) -> bool {
    match shape {
        ShellArgumentShape::One { prefix, suffix } => {
            (prefix.is_empty() || prefix.starts_with(['-', '+']))
                && suffix
                    .chars()
                    .all(|character| character.is_ascii_alphabetic() || character == '-')
        }
        ShellArgumentShape::Paths { prefix } => prefix.starts_with(['-', '+']),
        ShellArgumentShape::Many => true,
    }
}
