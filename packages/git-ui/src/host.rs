//! Extension seam for hosts that embed the git UI.
//!
//! The standalone binary uses [`StandaloneHost`]. A richer host (for example bcode with agent
//! access) can contribute menu entries without the UI depending on that host.

use crate::popup::MenuItem;

/// What a host contribution relates to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostContext {
    /// Neither a commit nor a file in the Files panel is selected.
    ///
    /// Nothing need be staged.
    StagedChanges,
    /// A selected commit.
    Commit(String),
    /// A selected file path.
    File(String),
}

/// Host-provided capabilities. Every method has a neutral default.
pub trait GitUiHost: Send + Sync {
    /// Host name shown in the command palette's title.
    fn name(&self) -> String {
        "bcode git".to_owned()
    }

    /// Extra menu entries for a context, appended to the command palette.
    ///
    /// Their hotkeys do not select them, as typing filters the palette.
    fn menu_items(&self, _context: &HostContext) -> Vec<MenuItem> {
        Vec::new()
    }

    /// Open a web page (such as a pull request) in the user's browser, without suspending the
    /// UI. The default asks the platform's opener, never a command interpreter.
    ///
    /// # Errors
    /// Returns a description when the opener cannot be started.
    fn open_url(&self, url: &str) -> Result<(), String> {
        open::that_detached(url).map_err(|error| error.to_string())
    }
}

/// Host with no extra capabilities.
#[derive(Debug, Clone, Copy, Default)]
pub struct StandaloneHost;

impl GitUiHost for StandaloneHost {}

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
            StandaloneHost.open_url(&url).expect("opened");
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
                    "host::tests::the_opener_gets_the_url_as_one_argument",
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
