//! One address, and how commands get there.
use bcode_machine_models::MachineCommand;
use std::{
    path::PathBuf,
    process::{Command, Stdio},
};

/// Runs as `sh -c REACH ssh COUNT WORD... [COMMAND]`, where so many words are for `ssh`. The command
/// arrives as Base64 text inside quotes that every login shell reads alike, and a POSIX shell runs it.
/// Where it cannot be written or read as such, nothing runs and that is a failure.
const REACH: &str = r#"count=$1; shift
if [ $# -le "$count" ]; then exec "$0" "$@"; fi
while [ "$count" -gt 0 ]; do set -- "$@" "$1"; shift; count=$((count - 1)); done
command=$(printf %s "$1" | base64) && command=$(printf %s "$command" | tr -d '\n') || exit
shift
exec "$0" "$@" "exec sh -c 'bcode_command=\$(echo $command | base64 -d) && eval \"\$bcode_command\"'""#;

/// What came of a short command.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Answer {
    /// It ran there, and whether it succeeded.
    Ran(bool),
    /// The computer is there and wants a password or another key.
    Asks,
    /// The computer is there and showed another host key than the expected one, or an unknown one.
    OtherHostKey,
    /// Nothing answered, with the reason.
    Silent(String),
    /// There is no `ssh` here that works.
    NoProgram(String),
}

/// One address, with the `ssh` that connects to it.
#[derive(Clone, Debug)]
pub struct Connection {
    program: PathBuf,
    options: Vec<String>,
    address: String,
}

impl Connection {
    /// Connect as the user's own configuration says. The address must not begin with `-`.
    #[must_use]
    pub fn new(program: impl Into<PathBuf>, address: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            options: Vec::new(),
            address: address.into(),
        }
    }

    /// The same with these words for `ssh`. Every user of this computer can see them.
    #[must_use]
    pub fn with_options(mut self, options: impl IntoIterator<Item = String>) -> Self {
        self.options.extend(options);
        self
    }

    /// The local program that `machine-provider` wants: with one more argument it runs that there, and
    /// without one it opens a shell.
    #[must_use]
    pub fn command(&self, terminal: bool) -> MachineCommand {
        let terminal = if terminal { "-t" } else { "-T" };
        let words = self.options.iter().map(String::as_str);
        let words: Vec<_> = words.chain([terminal, "--", &self.address]).collect();
        let count = words.len().to_string();
        let program = self.program.to_string_lossy();
        let args = ["-c", REACH, &program, &count].into_iter().chain(words);
        MachineCommand {
            program: "sh".to_owned(),
            args: args.map(str::to_owned).collect(),
        }
    }

    /// Run a short command there without asking anybody anything.
    #[must_use]
    pub fn ask(&self, command: &str) -> Answer {
        let output = Command::new(&self.program)
            .args(["-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=4"])
            .args(&self.options)
            .args(["--", &self.address, command])
            .stdin(Stdio::null())
            .output();
        match output {
            // Every other status is the remote shell's.
            Ok(output) if output.status.code() == Some(255) => {
                refusal(&String::from_utf8_lossy(&output.stderr))
            }
            Ok(output) => Answer::Ran(output.status.success()),
            Err(error) => Answer::NoProgram(format!("could not run ssh: {error}")),
        }
    }
}

/// What a connection that was not made says about the computer.
fn refusal(error: &str) -> Answer {
    if error.contains("Host key verification failed") {
        return Answer::OtherHostKey;
    }
    let asks = ["Permission denied", "Too many authentication failures"];
    if asks.iter().any(|words| error.contains(words)) {
        return Answer::Asks;
    }
    let reason = error.lines().map(str::trim).rfind(|line| !line.is_empty());
    Answer::Silent(reason.unwrap_or("it cannot be reached").to_owned())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Shows each of its words but the last on a line, and runs the last as the other side would.
    const PROGRAM: &str = r#"#!/bin/sh
while [ $# -gt 1 ]; do echo "$1"; shift; done
exec sh -c "$1"
"#;

    #[test]
    fn options_stay_whole_and_the_command_arrives_unchanged() {
        let directory = tempfile::tempdir().expect("directory");
        let program = directory.path().join("ssh");
        // Another process writes it, as one that is open for writing cannot run.
        let written = Command::new("sh")
            .args(["-c", r#"printf %s "$1" >"$0" && chmod 755 "$0""#])
            .args([program.as_os_str(), PROGRAM.as_ref()])
            .status();
        assert!(written.expect("shell").success());
        let connection = Connection::new(&program, "me@box")
            .with_options(["-o", "File=\"a b\"", ""].map(str::to_owned));
        let MachineCommand { program, args } = connection.command(false);
        let text = "it's $HOME \\ \"x\"\n%d";
        let command = format!("printf %s '{}'; exit 3", text.replace('\'', r"'\''"));
        let output = Command::new(program).args(args).arg(command).output();
        let output = output.expect("run");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("-o\nFile=\"a b\"\n\n-T\n--\nme@box\n{text}")
        );
        assert_eq!(output.status.code(), Some(3));
    }

    #[test]
    fn what_a_connection_says_is_told_apart() {
        let told = [
            ("x@y: Permission denied (publickey).\n", Answer::Asks),
            ("@@@\nHost key verification failed.\n", Answer::OtherHostKey),
            (
                "warning\ntimed out\n",
                Answer::Silent("timed out".to_owned()),
            ),
            ("", Answer::Silent("it cannot be reached".to_owned())),
        ];
        for (error, answer) in told {
            assert_eq!(refusal(error), answer);
        }
        let missing = Connection::new("/nonexistent/ssh", "box").ask("true");
        assert!(matches!(missing, Answer::NoProgram(_)));
    }
}
