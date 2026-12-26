//! Running a command for `bcode machine run` on one of several machines.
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
    let mut said = String::new();
    output.add_to(&mut said);
    errors.add_to(&mut said);
    let problem = match ended.transpose().map_err(failed)? {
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
    async fn a_command_that_hangs_ends_with_its_time() {
        let limit = Some(Duration::from_millis(300));
        let error = run(&shell(), "echo begun; exec sleep 20", limit).await;
        let error = error.expect_err("late");
        assert!(error.starts_with("begun\n") && error.contains("the time is up"));
    }
}
