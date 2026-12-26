//! The desktop's clipboard and URL opener, for hosts that run on the user's own terminal.

use crate::host::HostError;

/// Copy `text` with the platform's clipboard command (`pbcopy`, `clip`, or `wl-copy`,
/// `xclip`, `xsel`, whichever is installed).
///
/// # Errors
///
/// * [`HostError`] when no clipboard command is available or it fails.
pub fn copy_to_clipboard(text: &str) -> Result<(), HostError> {
    use std::io::Write as _;
    let candidates: &[&[&str]] = if cfg!(target_os = "macos") {
        &[&["pbcopy"]]
    } else if cfg!(windows) {
        &[&["clip"]]
    } else {
        &[
            &["wl-copy"],
            &["xclip", "-selection", "clipboard"],
            &["xsel", "--clipboard", "--input"],
        ]
    };
    for candidate in candidates {
        let Ok(mut child) = std::process::Command::new(candidate[0])
            .args(&candidate[1..])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            continue;
        };
        let written = child
            .stdin
            .take()
            .is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
        let status = child.wait();
        if written && status.is_ok_and(|status| status.success()) {
            return Ok(());
        }
    }
    Err(HostError::failed("no clipboard command is available"))
}

/// Open `url` with the platform's opener (`open`, `start` or `xdg-open`) without waiting.
///
/// On Windows the URL passes through `cmd`, which can run parts of it as commands (after `&`,
/// for example), so do not pass untrusted URLs.
///
/// # Errors
///
/// * [`HostError`] when the opener cannot start.
pub fn open_url(url: &str) -> Result<(), HostError> {
    let mut command = if cfg!(target_os = "macos") {
        std::process::Command::new("open")
    } else if cfg!(windows) {
        let mut command = std::process::Command::new("cmd");
        command.args(["/C", "start", ""]);
        command
    } else {
        std::process::Command::new("xdg-open")
    };
    command
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(drop)
        .map_err(|error| HostError::failed(format!("cannot open {url}: {error}")))
}
