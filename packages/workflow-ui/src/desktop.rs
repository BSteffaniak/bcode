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

/// Open the web address `url` in the user's browser without waiting for it.
///
/// # Errors
///
/// * [`HostError`] when `url` is not a web address, or the opener cannot start or fails at once.
pub fn open_url(url: &str) -> Result<(), HostError> {
    bcode_desktop_open::open_web_url(url).map_err(|error| HostError::failed(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_web_addresses_open_as_urls() {
        for url in ["file:///x", r"\\host\x.exe", "x.exe"] {
            let error = open_url(url).expect_err(url);
            assert!(error.message.contains("not a web address"), "{error:?}");
        }
    }
}
