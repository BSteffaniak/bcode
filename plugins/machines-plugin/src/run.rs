//! Running a command for `bcode machine run` on one of several machines.
use crate::channel::{self, Errors};
use bcode_machine_models::MachineCommand;
use std::{fmt::Write as _, process::Stdio, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt as _};

/// How much of what a command prints is kept, of its output and of its errors each. All of them are
/// held in memory until they are shown.
const MOST_KEPT: usize = 1 << 20;

/// The beginning of what a program printed.
#[derive(Debug)]
pub struct Printed {
    most: usize,
    kept: Vec<u8>,
    left_out: u64,
}

impl Printed {
    /// Keeps so many bytes.
    #[must_use]
    pub const fn new(most: usize) -> Self {
        Self {
            most,
            kept: Vec::new(),
            left_out: 0,
        }
    }

    /// Read to the end, so that the program is not held up, and keep the beginning.
    pub async fn read(&mut self, mut from: impl AsyncRead + Unpin) {
        let mut part = vec![0; 16 * 1024];
        while let Ok(size @ 1..) = from.read(&mut part).await {
            let kept = size.min(self.most - self.kept.len());
            self.kept.extend_from_slice(&part[..kept]);
            self.left_out += (size - kept) as u64;
        }
    }

    /// Leave out what came after the command had ended: that is what the connection says as it closes.
    /// When it `broke`, that is why, and only the mark goes.
    fn cut_after_command(&mut self, broke: bool) {
        if let Some((at, next)) = channel::errors_end(&self.kept) {
            if broke {
                self.kept.drain(at..next);
            } else {
                self.kept.truncate(at);
            }
        }
    }

    pub fn add_to(&self, text: &mut String) {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&String::from_utf8_lossy(&self.kept));
        if self.left_out > 0 {
            let _ = write!(
                text,
                "\n({} more bytes are left out; write them to a file there)\n",
                self.left_out
            );
        }
    }
}

/// Whether the connection may have ended by itself, and not with the command: OpenSSH then ends with
/// 255. A command that does so too is not told apart.
fn broke(status: std::process::ExitStatus) -> bool {
    status.code().is_none_or(|code| code == 255)
}

/// Run a command, or a shell without one, with this process's input and output. With a terminal, that
/// is left to it. Otherwise what the connection says after the command has ended is left out, unless it broke.
///
/// # Errors
/// When it could not be run.
pub async fn attached(
    reach: &MachineCommand,
    command: Option<&str>,
    terminal: bool,
    output: Stdio,
) -> Result<std::process::ExitStatus, String> {
    let failed = |error| format!("could not run {}: {error}", reach.program);
    let mut program = tokio::process::Command::new(&reach.program);
    program
        .args(&reach.args)
        .args(command)
        .stdout(output)
        // Whoever stops waiting ends the connection.
        .kill_on_drop(true);
    if terminal {
        return program.status().await.map_err(failed);
    }
    let mut child = program.stderr(Stdio::piped()).spawn().map_err(failed)?;
    let errors = child.stderr.take().map(|stderr| {
        let errors = Errors::read(stderr, Some(channel::shows()));
        errors.begin();
        errors
    });
    let status = child.wait().await.map_err(failed)?;
    if let Some(errors) = errors {
        let kept = errors.finish().await;
        if broke(status) {
            channel::shows()(&kept);
        }
    }
    Ok(status)
}

/// Run a command without input. Returns what it printed.
///
/// # Errors
/// Fails with what it printed when the command does, or when it takes longer than `limit`.
pub async fn run(
    reach: &MachineCommand,
    command: &str,
    limit: Option<Duration>,
) -> Result<String, String> {
    let failed = |error| format!("could not run {}: {error}", reach.program);
    let mut child = tokio::process::Command::new(&reach.program)
        .args(&reach.args)
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(failed)?;
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return Err(format!("could not run {}", reach.program));
    };
    let (mut output, mut errors) = (Printed::new(MOST_KEPT), Printed::new(MOST_KEPT));
    let ended = async {
        futures_util::future::join(output.read(stdout), errors.read(stderr)).await;
        child.wait().await
    };
    let ended = match limit {
        None => Some(ended.await),
        Some(limit) => tokio::time::timeout(limit, ended).await.ok(),
    };
    let ended = ended.transpose().map_err(failed)?;
    errors.cut_after_command(ended.is_some_and(broke));
    let mut said = String::new();
    output.add_to(&mut said);
    errors.add_to(&mut said);
    let problem = match ended {
        Some(status) if status.success() => return Ok(said),
        Some(_) => "the command failed",
        None => "the time is up; the command may still run there",
    };
    Err(format!("{said}\n{problem}").trim_start().to_owned())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn shell() -> MachineCommand {
        MachineCommand {
            program: "sh".to_owned(),
            args: vec!["-c".to_owned()],
        }
    }

    #[tokio::test]
    async fn much_output_is_cut_and_the_command_still_ends() {
        let much = "head -c 3000000 /dev/zero | tr '\\0' a; echo; echo oops >&2";
        let said = run(&shell(), much, None).await.expect("done");
        assert!(said.len() < MOST_KEPT + 200, "{}", said.len());
        assert!(said.contains("1951425 more bytes are left out"));
        assert!(said.ends_with("oops\n"));
    }

    #[tokio::test]
    async fn what_a_connection_says_after_a_command_is_left_out() {
        // The connection complains as it closes, whatever the command did.
        let connection = |then: &str| MachineCommand {
            program: "sh".to_owned(),
            args: vec![
                "-c".to_owned(),
                format!("sh -c \"$0\"; s=$?; echo 'send disconnect: Broken pipe' >&2; {then}"),
            ],
        };
        let command = |what: &str| crate::setup::login_shell_after("", what);
        let said = run(
            &connection("exit $s"),
            &command("echo 'it'\\''s'; echo oops >&2"),
            None,
        )
        .await;
        assert_eq!(said.expect("done"), "it's\noops\n");
        let error = run(
            &connection("exit $s"),
            &command("echo oops >&2; exit 3"),
            None,
        )
        .await;
        let error = error.expect_err("failed");
        assert_eq!(error, "oops\n\nthe command failed");
        // Nobody knows how this one ended, so that all is told.
        let broken = "echo half >&2; kill -9 $PPID; kill -9 $$";
        let error = run(&connection("exit 255"), &command(broken), None).await;
        let error = error.expect_err("unknown");
        assert!(
            error.contains("half") && error.contains("Broken pipe"),
            "{error}"
        );
        // It broke after the command, whose result did not arrive.
        let error = run(&connection("exit 255"), &command("echo oops >&2"), None).await;
        let error = error.expect_err("broke");
        assert_eq!(
            error,
            "oops\nsend disconnect: Broken pipe\n\nthe command failed"
        );
        let status = attached(
            &connection("exit $s"),
            Some(&command("exit 3")),
            false,
            Stdio::inherit(),
        )
        .await;
        assert_eq!(status.expect("run").code(), Some(3));
    }

    #[tokio::test]
    async fn a_command_that_hangs_ends_with_its_time() {
        let limit = Some(Duration::from_millis(300));
        let error = run(&shell(), "echo begun; exec sleep 20", limit).await;
        let error = error.expect_err("late");
        assert!(error.starts_with("begun\n") && error.contains("the time is up"));
    }
}
