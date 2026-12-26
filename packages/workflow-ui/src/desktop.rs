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

/// Open `url` with the platform's opener without waiting for the application. No command
/// interpreter reads the URL.
///
/// # Errors
///
/// * [`HostError`] when the opener cannot start or fails at once.
pub fn open_url(url: &str) -> Result<(), HostError> {
    open::that_detached(url)
        .map_err(|error| HostError::failed(format!("cannot open {url}: {error}")))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// The URL the test's child process opens.
    const URL: &str = "BCODE_TEST_OPEN_URL";

    /// The test runs itself in a child whose only opener records its arguments.
    #[test]
    fn the_opener_gets_the_url_as_one_argument() {
        use std::os::unix::fs::PermissionsExt as _;
        if let Ok(url) = std::env::var(URL) {
            open_url(&url).expect("opened");
            return;
        }
        let directory = tempfile::tempdir().expect("directory");
        let opener = directory.path().join("xdg-open");
        std::fs::write(
            &opener,
            "#!/bin/sh\nprintf '%s\\n' \"$#\" \"$1\" > \"$0.out\"\n",
        )
        .expect("opener");
        std::fs::set_permissions(&opener, std::fs::Permissions::from_mode(0o755)).expect("mode");
        for url in [
            "https://example.test/pull/1",
            "https://example.test/?a=1&b=2|c;d^e%20\"f\" $(g) `h` 'i'",
        ] {
            let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args([
                    "--exact",
                    "desktop::tests::the_opener_gets_the_url_as_one_argument",
                ])
                .env("PATH", directory.path())
                .env(URL, url)
                .status()
                .expect("child");
            assert!(status.success());
            assert_eq!(
                std::fs::read_to_string(directory.path().join("xdg-open.out")).expect("arguments"),
                format!("1\n{url}\n")
            );
        }
    }
}
