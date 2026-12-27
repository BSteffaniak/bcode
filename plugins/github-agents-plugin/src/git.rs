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
    run_with(directory, program, arguments, input, &[])
}

/// The same with these variables in the program's environment besides.
pub fn run_with(
    directory: &Path,
    program: &str,
    arguments: &[&str],
    input: Option<&str>,
    variables: &[(&str, &str)],
) -> Result<String, String> {
    let mut child = Command::new(program)
        .args(arguments)
        .envs(variables.iter().copied())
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

/// Refuses changes, as `git diff --raw --no-renames -z` lists them, to a file that may not change, and
/// those that make a link or a submodule.
pub fn check_changes(raw: &str, may_change: impl Fn(&str) -> bool) -> Result<(), String> {
    let mut fields = raw.split('\0').filter(|field| !field.is_empty());
    while let (Some(modes), Some(file)) = (fields.next(), fields.next()) {
        let mode = modes.split(' ').nth(1).unwrap_or_default();
        if !["100644", "100755", "000000"].contains(&mode) || !may_change(file) {
            return Err(format!("{file} may not be changed like this."));
        }
    }
    Ok(())
}
