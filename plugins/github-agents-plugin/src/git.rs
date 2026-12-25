//! Running Git and other programs in a checkout.
use std::{
    io::Write as _,
    path::Path,
    process::{Command, Stdio},
};

/// The output of a program that has to succeed.
pub fn output(directory: &Path, program: &str, arguments: &[&str]) -> Result<String, String> {
    run(directory, program, arguments, None)
}

/// The output of Git, which has to succeed.
pub fn git(directory: &Path, arguments: &[&str]) -> Result<String, String> {
    run(directory, "git", arguments, None)
}

/// The output of a program that has to succeed and reads this text.
pub fn run(
    directory: &Path,
    program: &str,
    arguments: &[&str],
    input: Option<&str>,
) -> Result<String, String> {
    let mut child = Command::new(program)
        .args(arguments)
        .current_dir(directory)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("could not run {program}: {error}"))?;
    // These programs read all input before they write much.
    if let (Some(text), Some(mut pipe)) = (input, child.stdin.take()) {
        pipe.write_all(text.as_bytes())
            .map_err(|error| format!("{program}: {error}"))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|error| format!("{program}: {error}"))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    Err(format!(
        "{program} {}: {}",
        arguments.first().unwrap_or(&""),
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}
