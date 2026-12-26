//! One shell on a machine that runs command after command.
//!
//! Reaching a machine can take seconds, however short the command. A channel is reached once.
use crate::setup::quote;
use base64::Engine as _;
use bcode_machine_models::MachineCommand;
use std::{collections::BTreeMap, fmt::Write as _, process::Stdio, sync::Mutex};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
};

/// Larger input gets its own connection. The shell holds what it reads here in memory.
pub const MOST_INPUT: usize = 1 << 20;

/// Ends the input of a command, and with its status the output. The first is no base64.
const END: &str = "--bcode-end--";

pub struct Channel {
    /// Ends with the channel.
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Channel {
    pub fn open(reach: &MachineCommand) -> Result<Self, String> {
        let failed = |error| format!("could not run {}: {error}", reach.program);
        let mut child = Command::new(&reach.program)
            .args(&reach.args)
            .arg("exec sh")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(failed)?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(format!("could not run {}", reach.program));
        };
        Ok(Self {
            _child: child,
            stdin,
            stdout: BufReader::new(stdout),
        })
    }

    /// Run a command line with this input. Returns whether it succeeded and what it printed, or
    /// nothing when the connection ended. The channel is of no use then.
    pub async fn run(&mut self, command: &str, input: &[u8]) -> Option<(bool, Vec<u8>)> {
        let mut output = Vec::new();
        let succeeded = self.run_into(command, input, &mut output).await?;
        Some((succeeded, output))
    }

    /// The same, with what it printed so far in `output` for whoever stops waiting. The channel is of
    /// no use then either.
    pub async fn run_into(
        &mut self,
        command: &str,
        input: &[u8],
        output: &mut Vec<u8>,
    ) -> Option<bool> {
        let script = script(command, input);
        self.stdin.write_all(script.as_bytes()).await.ok()?;
        self.stdin.flush().await.ok()?;
        loop {
            let start = output.len();
            if self.stdout.read_until(b'\n', output).await.ok()? == 0 {
                return None;
            }
            if let Some(status) = output[start..].strip_prefix(END.as_bytes()) {
                let succeeded = status.trim_ascii() == b"0";
                // Without the line break before the end mark.
                output.truncate(start.saturating_sub(1));
                return Some(succeeded);
            }
        }
    }
}

fn script(command: &str, input: &[u8]) -> String {
    let command = quote(command);
    let mut script = if input.is_empty() {
        format!("sh -c {command} </dev/null\n")
    } else {
        // Without it the command would run on empty input, and might succeed.
        let mut script = format!(
            "if command -v base64 >/dev/null; then base64 -d 2>/dev/null <<'{END}' | sh -c {command}\n"
        );
        let input = base64::engine::general_purpose::STANDARD.encode(input);
        for start in (0..input.len()).step_by(76) {
            script.push_str(&input[start..input.len().min(start + 76)]);
            script.push('\n');
        }
        let _ = writeln!(
            script,
            "{END}\nelse echo 'this machine has no base64' >&2; (exit 127); fi"
        );
        script
    };
    let _ = writeln!(script, "printf '\\n%s %s\\n' '{END}' \"$?\"");
    script
}

/// The idle channels to a provider's machines.
#[derive(Default)]
pub struct Channels(Mutex<BTreeMap<String, Channel>>);

impl Channels {
    /// Take the channel to this machine. Whoever does not finish with it does not put it back.
    pub fn take(&self, id: &str) -> Option<Channel> {
        self.0.lock().ok()?.remove(id)
    }

    pub fn put(&self, id: &str, channel: Channel) {
        if let Ok(mut channels) = self.0.lock() {
            channels.insert(id.to_owned(), channel);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn commands_follow_each_other_and_keep_their_input_and_output() {
        let reach = MachineCommand {
            program: "sh".to_owned(),
            args: vec!["-c".to_owned()],
        };
        let mut channel = Channel::open(&reach).expect("channel");
        let bytes: Vec<u8> = (0..200_000_u32).map(|n| n.to_le_bytes()[0]).collect();
        let mut run = async |command: &str, input: &[u8]| channel.run(command, input).await;
        assert_eq!(run("cat", &bytes).await, Some((true, bytes.clone())));
        // Neither ends the channel, nor does what is left of the input reach the next command.
        assert_eq!(
            run("printf 'a\\n'; exit 3", &bytes).await,
            Some((false, b"a\n".to_vec()))
        );
        assert_eq!(
            run("cat; echo \"it's\"", b"").await,
            Some((true, b"it's\n".to_vec()))
        );
        assert_eq!(run("exec true", b"x").await, Some((true, Vec::new())));
        assert_eq!(run("kill -9 $PPID", b"").await, None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_command_does_not_run_without_its_input() {
        let directory = tempfile::tempdir().expect("directory");
        std::os::unix::fs::symlink("/bin/sh", directory.path().join("sh")).expect("shell");
        let reach = MachineCommand {
            program: "/bin/sh".to_owned(),
            args: vec![
                "-c".to_owned(),
                format!("PATH='{}'; eval \"$0\"", directory.path().display()),
            ],
        };
        let mut channel = Channel::open(&reach).expect("channel");
        let answer = channel.run("sh -s", b"exit 0").await;
        assert_eq!(answer, Some((false, Vec::new())));
        assert_eq!(channel.run("exit 0", b"").await, Some((true, Vec::new())));
    }
}
