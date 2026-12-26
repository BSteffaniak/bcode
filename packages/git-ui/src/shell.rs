//! Programs and shell commands run from the UI.
//!
//! Names from the repository (files, branches, ...) are data. They never become part of a command
//! line that a shell parses: programs get them as arguments, and the user's custom commands read
//! them from environment variables. So no name needs quoting, which differs from shell to shell.

use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// Shells that read `"$NAME"` as the value of an environment variable, as one word. `csh` and
/// `tcsh` do not: a line break in the value is an error there.
const VARIABLE_SHELLS: &[&str] = &[
    "ash", "bash", "dash", "fish", "ksh", "mksh", "sh", "yash", "zsh",
];

/// The variable that holds a `"` for `cmd`.
const CMD_QUOTE: &str = "BCODE_GIT_QUOTE";

/// A command line the user wrote, for their shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellCommand {
    text: String,
    variables: Vec<(String, String)>,
    shown: String,
}

impl From<String> for ShellCommand {
    fn from(text: String) -> Self {
        Self {
            shown: text.clone(),
            text,
            variables: Vec::new(),
        }
    }
}

impl ShellCommand {
    /// `template` with every placeholder that `value` knows read from an environment variable.
    pub fn expand(template: &str, value: impl Fn(&str) -> Option<String>) -> Self {
        Self::expand_for(template, value, cfg!(windows))
    }

    fn expand_for(template: &str, value: impl Fn(&str) -> Option<String>, windows: bool) -> Self {
        let mut line: Box<dyn Line> = if windows {
            Box::new(CmdLine::default())
        } else {
            Box::new(PosixLine::default())
        };
        let mut variables = Vec::new();
        let mut shown = String::with_capacity(template.len());
        let mut rest = template;
        while !rest.is_empty() {
            if rest.starts_with('{')
                && let Some(end) = rest.find('}')
                && let Some(value) = value(&rest[1..end])
            {
                let variable = format!("BCODE_GIT_VALUE_{}", variables.len() + 1);
                shown.push_str(&shown_value(&value));
                variables.push((variable.clone(), line.escaped(value)));
                line.push_variable(&variable);
                rest = &rest[end + 1..];
                continue;
            }
            let (text, after) = rest.split_at(line.push_text(rest));
            shown.push_str(text);
            rest = after;
        }
        Self {
            text: line.into_text(),
            variables,
            shown,
        }
    }

    /// The command as the user reads it, with the values in it. It is not for running.
    #[must_use]
    pub fn shown(&self) -> &str {
        &self.shown
    }

    /// The environment variables that [`Self::invocation`] needs: the values, and on Windows the
    /// quote.
    #[must_use]
    pub fn variables(&self) -> Vec<(&str, &str)> {
        self.variables_for(cfg!(windows))
    }

    fn variables_for(&self, windows: bool) -> Vec<(&str, &str)> {
        self.variables
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .chain((windows && self.text.contains('"')).then_some((CMD_QUOTE, "\"")))
            .collect()
    }

    /// The shell and its arguments for running the command, which needs [`Self::variables`].
    ///
    /// The shell is `$SHELL`, else `sh`; on Windows it is `cmd`. A `$SHELL` that reads variables
    /// in another way than `"$NAME"` gives way to `sh` for commands with values.
    #[must_use]
    pub fn invocation(&self) -> (OsString, Vec<OsString>) {
        self.invocation_for(std::env::var_os("SHELL"), cfg!(windows))
    }

    fn invocation_for(&self, shell: Option<OsString>, windows: bool) -> (OsString, Vec<OsString>) {
        if windows {
            // Whoever starts the process writes a `"` in an argument as `\"`, which `cmd` does not
            // understand. `cmd` puts `%NAME%` in before it parses the line, so a quote from there
            // counts as one. With `/S`, it removes just the quotes around the whole argument.
            let mut text = self.text.replace('"', &format!("%{CMD_QUOTE}%"));
            if text.ends_with('\\') {
                // At the end of a quoted argument, backslashes would be doubled.
                text.push(' ');
            }
            let mut arguments: Vec<OsString> = Vec::new();
            if !self.variables.is_empty() {
                arguments.push("/V:ON".into());
            }
            arguments.extend(["/S".into(), "/C".into(), text.into()]);
            return ("cmd".into(), arguments);
        }
        let shell = shell
            .filter(|shell| {
                self.variables.is_empty()
                    || Path::new(shell)
                        .file_name()
                        .and_then(OsStr::to_str)
                        .is_some_and(|name| VARIABLE_SHELLS.contains(&name))
            })
            .unwrap_or_else(|| "sh".into());
        (shell, vec!["-c".into(), OsString::from(&self.text)])
    }

    /// The process that runs the command.
    #[must_use]
    pub fn process(&self) -> std::process::Command {
        let (shell, arguments) = self.invocation();
        let mut process = std::process::Command::new(shell);
        process.args(arguments).envs(self.variables());
        process
    }
}

/// A command line being written, which follows how its shell reads quotes.
trait Line {
    /// Add the next piece of `rest`, which is not empty, and return its length.
    fn push_text(&mut self, rest: &str) -> usize;

    /// The value to give a variable that comes next, so that programs read it as `value`.
    fn escaped(&self, value: String) -> String;

    /// Add the value of the environment variable `name`, as one word or as part of the word or
    /// quoted text it stands in.
    fn push_variable(&mut self, name: &str);

    fn into_text(self: Box<Self>) -> String;
}

/// A line for a shell such as `sh` or `fish`.
#[derive(Default)]
struct PosixLine {
    text: String,
    /// What the end of the text is inside of, outermost first, by the character that ends it: a
    /// quote, a backtick, or the `)` of a command substitution or a group.
    open: Vec<char>,
}

impl Line for PosixLine {
    fn push_text(&mut self, rest: &str) -> usize {
        let mut characters = rest.chars();
        let next = characters.next().unwrap_or_default();
        let mut length = next.len_utf8();
        let inside = self.open.last().copied();
        if next == '\\' && inside != Some('\'') {
            length += characters.next().map_or(0, char::len_utf8);
        } else if inside == Some(next) {
            self.open.pop();
        } else {
            match (next, inside) {
                (_, Some('\'')) => {}
                // Within a substitution, quoting begins anew, also between double quotes.
                ('$', _) if rest.starts_with("$(") => {
                    length = 2;
                    self.open.push(')');
                }
                ('`', _) => self.open.push('`'),
                (_, Some('"')) => {}
                ('"' | '\'', _) => self.open.push(next),
                ('(', _) => self.open.push(')'),
                _ => {}
            }
        }
        self.text.push_str(&rest[..length]);
        length
    }

    fn escaped(&self, value: String) -> String {
        value
    }

    fn push_variable(&mut self, name: &str) {
        // Within quotes, those end before the variable and begin again after it.
        let quote = self
            .open
            .last()
            .copied()
            .filter(|open| matches!(open, '"' | '\''));
        self.text.extend(quote);
        let _ = write!(self.text, "\"${name}\"");
        self.text.extend(quote);
    }

    fn into_text(self: Box<Self>) -> String {
        self.text
    }
}

/// A line for `cmd` with delayed expansion: `!NAME!` is put in after the line is parsed.
#[derive(Default)]
struct CmdLine {
    text: String,
    quoted: bool,
    /// Length of the text when it ended with a quote that a variable's word was closed with.
    closed: Option<usize>,
}

impl CmdLine {
    /// Begin quoted text. Programs read `""` and `\"` as a literal quote, so a word that was just
    /// closed goes on instead, and backslashes before the quote are taken into it.
    fn open_quote(&mut self) {
        let start = self.text.trim_end_matches('\\').len();
        if self.closed == Some(start) {
            self.text.remove(start - 1);
        } else {
            self.text.insert(start, '"');
        }
    }
}

impl Line for CmdLine {
    fn push_text(&mut self, rest: &str) -> usize {
        if rest.starts_with("^\"") && !self.quoted {
            self.text.push_str("^\"");
            return 2;
        }
        let next = rest.chars().next().unwrap_or_default();
        if next == '"' {
            self.quoted = !self.quoted;
            if self.quoted && self.closed == Some(self.text.len()) {
                self.text.pop();
                return 1;
            }
        }
        self.text.push(next);
        next.len_utf8()
    }

    /// Within a quoted argument, a `"`, and the backslashes before it or at the end, need a
    /// backslash each.
    fn escaped(&self, value: String) -> String {
        let mut text = String::with_capacity(value.len());
        let mut backslashes = self.text.len() - self.text.trim_end_matches('\\').len();
        for character in value.chars() {
            if character == '"' {
                text.extend(std::iter::repeat_n('\\', backslashes + 1));
            }
            backslashes = if character == '\\' {
                backslashes + 1
            } else {
                0
            };
            text.push(character);
        }
        text.extend(std::iter::repeat_n('\\', backslashes));
        text
    }

    fn push_variable(&mut self, name: &str) {
        if self.quoted {
            let _ = write!(self.text, "!{name}!");
        } else {
            self.open_quote();
            let _ = write!(self.text, "!{name}!\"");
            self.closed = Some(self.text.len());
        }
    }

    fn into_text(self: Box<Self>) -> String {
        self.text
    }
}

/// `value` as [`ShellCommand::shown`] shows it: quoted, unless it is plain.
fn shown_value(value: &str) -> String {
    if value
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || "-_./:@+=,".contains(ch))
        && !value.is_empty()
    {
        value.to_owned()
    } else {
        format!("{value:?}")
    }
}

/// The program and arguments that open `path`, at `line` when `editor` is known to take one.
///
/// `editor` is what the user configured, which may hold options. As git does, `sh` reads it and
/// gets the path as an argument beside it; on Windows it is split into words.
#[must_use]
pub fn editor_invocation(editor: &str, path: &Path, line: Option<u32>) -> Vec<OsString> {
    let mut arguments = Vec::new();
    let words = words(editor);
    let program = words
        .first()
        .and_then(|program| Path::new(program).file_stem())
        .and_then(OsStr::to_str)
        .unwrap_or_default();
    match (line, program) {
        (
            Some(line),
            "vi" | "vim" | "nvim" | "nano" | "emacs" | "emacsclient" | "hx" | "kak" | "micro"
            | "helix",
        ) => arguments.extend([format!("+{line}").into(), path.into()]),
        (Some(line), "code" | "code-insiders" | "cursor" | "zed") => {
            let mut target = OsString::from(path);
            target.push(format!(":{line}"));
            arguments.extend(["--goto".into(), target]);
        }
        _ => arguments.push(path.into()),
    }
    let mut invocation: Vec<OsString> = if cfg!(windows) {
        let mut words = words.into_iter();
        let program = words.next().unwrap_or_default();
        let program = windows_program(
            &program,
            &std::env::var_os("PATH").unwrap_or_default(),
            &std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into()),
        );
        std::iter::once(program)
            .chain(words.map(OsString::from))
            .collect()
    } else {
        vec![
            "sh".into(),
            "-c".into(),
            format!("{editor} \"$@\"").into(),
            editor.into(),
        ]
    };
    invocation.extend(arguments);
    invocation
}

/// The words of `text`, where quotes keep blanks. A backslash is an ordinary character.
fn words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    for ch in text.chars() {
        match (ch, quote) {
            ('"' | '\'', None) => {
                quote = Some(ch);
                word.get_or_insert_default();
            }
            (_, Some(open)) if open == ch => quote = None,
            (_, None) if ch.is_whitespace() => words.extend(word.take()),
            _ => word.get_or_insert_default().push(ch),
        }
    }
    words.extend(word);
    words
}

/// The file `program` names on Windows, found as `cmd` finds it: scripts such as `code.cmd` are
/// not found by their bare name otherwise.
fn windows_program(program: &str, path: &OsStr, extensions: &str) -> OsString {
    let name = Path::new(program);
    if name.extension().is_some() {
        return program.into();
    }
    let directories: Vec<PathBuf> = if name.components().count() > 1 {
        vec![PathBuf::new()]
    } else {
        std::env::split_paths(path).collect()
    };
    directories
        .iter()
        .flat_map(|directory| {
            extensions
                .split(';')
                .filter(|extension| !extension.is_empty())
                .map(move |extension| directory.join(format!("{program}{extension}")))
        })
        .find(|candidate| candidate.is_file())
        .map_or_else(|| program.into(), PathBuf::into_os_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Names that some shell would read as more than a name.
    const NAMES: &[&str] = &[
        "plain.txt",
        "two words.txt",
        "\\';echo INJECTED;#.txt",
        "';echo INJECTED;'",
        "\";echo INJECTED;\"",
        "$(echo INJECTED)`echo INJECTED`(echo INJECTED)",
        "a&echo INJECTED&|;<>*?~{branch}%PATH%!PATH!$HOME",
        "line\nbreak",
        "\\",
        "-rf",
        "",
    ];

    /// The installed shells that custom commands may run in.
    #[cfg(unix)]
    fn shells() -> Vec<PathBuf> {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let shells: Vec<PathBuf> = VARIABLE_SHELLS
            .iter()
            .filter_map(|shell| {
                std::env::split_paths(&path)
                    .map(|directory| directory.join(shell))
                    .find(|program| program.is_file())
            })
            .collect();
        assert_ne!(shells, Vec::<std::path::PathBuf>::new());
        shells
    }

    #[cfg(unix)]
    fn output(program: &OsStr, arguments: &[OsString], variables: &[(&str, &str)]) -> String {
        let output = std::process::Command::new(program)
            .args(arguments)
            .envs(variables.iter().copied())
            .output()
            .expect("run");
        assert!(output.status.success(), "{program:?}: {output:?}");
        String::from_utf8(output.stdout).expect("text")
    }

    #[cfg(unix)]
    #[test]
    fn custom_commands_get_values_as_they_are_in_every_shell() {
        for shell in shells() {
            for name in NAMES {
                for (template, expected) in [
                    ("printf '<%s>' {file} end", format!("<{name}><end>")),
                    (
                        "printf '<%s>' \"a {file} b\" end",
                        format!("<a {name} b><end>"),
                    ),
                    (
                        "printf '<%s>' 'a {file} b' end",
                        format!("<a {name} b><end>"),
                    ),
                    (
                        "printf '<%s>' --x={file}/{file}",
                        format!("<--x={name}/{name}>"),
                    ),
                    (
                        "printf '<%s>' \"$(printf '[%s]' {file} 'a {file}' \"b {file}\")\" {file}",
                        format!("<[{name}][a {name}][b {name}]><{name}>"),
                    ),
                ] {
                    let command = ShellCommand::expand(template, |placeholder| {
                        (placeholder == "file").then(|| (*name).to_owned())
                    });
                    let (program, arguments) =
                        command.invocation_for(Some(shell.clone().into()), false);
                    assert_eq!(program, shell.as_os_str());
                    assert_eq!(
                        output(&program, &arguments, &command.variables()),
                        expected,
                        "{shell:?} {template}"
                    );
                }
            }
        }
    }

    /// `fish` has no backticks, and `sh` drops line breaks at the end of what they give.
    #[cfg(unix)]
    #[test]
    fn values_in_backticks_and_groups_stay_one_word() {
        for shell in shells().iter().filter(|shell| !shell.ends_with("fish")) {
            for name in NAMES {
                let command = ShellCommand::expand(
                    "(printf '<%s>' {file}); printf '<%s>' \"`printf '[%s]' {file}`\" {file} \\` \\\" {file}",
                    |_| Some((*name).to_owned()),
                );
                let (program, arguments) =
                    command.invocation_for(Some(shell.clone().into()), false);
                assert_eq!(
                    output(&program, &arguments, &command.variables()),
                    format!("<{name}><[{name}]><{name}><`><\"><{name}>"),
                    "{shell:?}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn editors_get_the_path_as_one_argument() {
        for name in NAMES {
            let path = Path::new("/repo").join(name);
            let shown = path.to_str().expect("text");
            for (editor, line, expected) in [
                ("printf '<%s>'", Some(3), format!("<{shown}>")),
                ("printf '<%s>' --wait", None, format!("<--wait><{shown}>")),
            ] {
                let invocation = editor_invocation(editor, &path, line);
                assert_eq!(output(&invocation[0], &invocation[1..], &[]), expected);
            }
        }
    }

    #[test]
    fn known_editors_open_at_the_line() {
        let path = Path::new("/repo/a b.rs");
        for (editor, expected) in [
            ("nvim", &["+7", "/repo/a b.rs"][..]),
            ("/usr/bin/vim -u none", &["+7", "/repo/a b.rs"]),
            ("code --wait", &["--goto", "/repo/a b.rs:7"]),
            ("other", &["/repo/a b.rs"]),
        ] {
            assert!(
                editor_invocation(editor, path, Some(7))
                    .ends_with(&expected.iter().map(OsString::from).collect::<Vec<_>>()),
                "{editor}"
            );
        }
    }

    #[test]
    fn values_never_enter_the_command_line() {
        for name in NAMES.iter().filter(|name| name.contains("INJECTED")) {
            for windows in [false, true] {
                let command = ShellCommand::expand_for(
                    "x {file} {unknown} {",
                    |placeholder| (placeholder == "file").then(|| (*name).to_owned()),
                    windows,
                );
                let (_, arguments) = command.invocation_for(None, windows);
                assert!(
                    !format!("{arguments:?}").contains("INJECTED"),
                    "{arguments:?}"
                );
                assert!(windows || command.variables()[0].1 == *name);
                assert!(command.text.ends_with(" {unknown} {"), "{}", command.text);
                assert!(command.shown().contains("INJECTED"));
            }
        }
    }

    /// The arguments a Windows program reads from `line`, by the rules of its C runtime.
    fn windows_arguments(line: &str) -> Vec<String> {
        let mut arguments = Vec::new();
        let mut argument: Option<String> = None;
        let mut quoted = false;
        let mut characters = line.chars().peekable();
        while let Some(next) = characters.next() {
            match next {
                '\\' => {
                    let mut count = 1;
                    while characters.next_if_eq(&'\\').is_some() {
                        count += 1;
                    }
                    let argument = argument.get_or_insert_default();
                    if characters.peek() == Some(&'"') {
                        argument.extend(std::iter::repeat_n('\\', count / 2));
                        if count % 2 == 1 {
                            argument.extend(characters.next());
                        }
                    } else {
                        argument.extend(std::iter::repeat_n('\\', count));
                    }
                }
                '"' if quoted && characters.next_if_eq(&'"').is_some() => {
                    argument.get_or_insert_default().push('"');
                }
                '"' => {
                    quoted = !quoted;
                    argument.get_or_insert_default();
                }
                ' ' if !quoted => arguments.extend(argument.take()),
                _ => argument.get_or_insert_default().push(next),
            }
        }
        arguments.extend(argument);
        arguments
    }

    #[test]
    fn windows_programs_get_values_as_one_argument() {
        for name in NAMES.iter().chain(&["a\\\"b", "src/a.rs", "end\\"]) {
            for (template, expected) in [
                (
                    "x {file} end",
                    vec!["x".to_owned(), (*name).to_owned(), "end".to_owned()],
                ),
                ("x \"a {file}\"", vec!["x".to_owned(), format!("a {name}")]),
                ("x {file}.bak", vec!["x".to_owned(), format!("{name}.bak")]),
                ("x {file}\" b\"", vec!["x".to_owned(), format!("{name} b")]),
                ("x --y={file}", vec!["x".to_owned(), format!("--y={name}")]),
                (
                    "x C:\\d\\{file}",
                    vec!["x".to_owned(), format!("C:\\d\\{name}")],
                ),
            ] {
                // Backslashes at the end of a value are doubled for the quote that mostly follows.
                if name.ends_with('\\') && template.contains("}\"") {
                    continue;
                }
                let command =
                    ShellCommand::expand_for(template, |_| Some((*name).to_owned()), true);
                let (program, arguments) = command.invocation_for(None, true);
                assert_eq!(program, "cmd");
                assert_eq!(arguments[..3], ["/V:ON", "/S", "/C"]);
                // What `cmd` does: `%NAME%`, then parsing, then `!NAME!`.
                let mut line = arguments[3].to_str().expect("text").to_owned();
                assert!(!line.contains('"'), "{line}");
                for (name, value) in command.variables_for(true).iter().rev() {
                    let mark = if *name == CMD_QUOTE { '%' } else { '!' };
                    line = line.replace(&format!("{mark}{name}{mark}"), value);
                }
                assert_eq!(windows_arguments(&line), expected, "{template}: {line}");
            }
        }
    }

    #[test]
    fn a_backslash_is_a_plain_character_on_windows() {
        let text = |template| ShellCommand::expand_for(template, |_| Some("a".into()), true).text;
        assert_eq!(
            text(r"x {repo}\{file}{file}"),
            r#"x "!BCODE_GIT_VALUE_1!\!BCODE_GIT_VALUE_2!!BCODE_GIT_VALUE_3!""#
        );
        assert_eq!(
            text(r#"x "{repo}\{file}" 'a b' ^" {file}"#),
            r#"x "!BCODE_GIT_VALUE_1!\!BCODE_GIT_VALUE_2!" 'a b' ^" "!BCODE_GIT_VALUE_3!""#
        );
        let plain = ShellCommand::from(r"dir C:\".to_owned());
        assert_eq!(
            plain.invocation_for(None, true).1,
            ["/S", "/C", r"dir C:\ "].map(OsString::from)
        );
        assert_eq!(plain.variables_for(true), []);
    }

    #[test]
    fn a_shell_with_other_variables_gives_way_only_for_values() {
        let plain = ShellCommand::from("ls".to_owned());
        let command = ShellCommand::expand("ls {file}", |_| Some("a".to_owned()));
        for shell in ["/usr/bin/nu", "/bin/csh", "/bin/tcsh"] {
            let shell = || Some(OsString::from(shell));
            assert_eq!(Some(plain.invocation_for(shell(), false).0), shell());
            assert_eq!(command.invocation_for(shell(), false).0, "sh");
        }
    }

    #[test]
    fn windows_editors_are_split_and_found_by_extension() {
        assert_eq!(
            words(r#""C:\Program Files\e.exe" -n  'a b' """#),
            [r"C:\Program Files\e.exe", "-n", "a b", ""]
        );
        let directory = tempfile::tempdir().expect("directory");
        std::fs::write(directory.path().join("code.CMD"), "").expect("script");
        let path = directory.path().as_os_str();
        assert_eq!(
            windows_program("code", path, ".EXE;.CMD"),
            directory.path().join("code.CMD")
        );
        assert_eq!(windows_program("code.exe", path, ".CMD"), "code.exe");
        assert_eq!(windows_program("missing", path, ".CMD"), "missing");
    }
}
