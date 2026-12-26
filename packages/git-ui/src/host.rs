//! Extension seam for hosts that embed the git UI.
//!
//! The standalone binary uses [`StandaloneHost`]. A richer host (for example bcode with agent
//! access) can contribute menu entries without the UI depending on that host.

use std::ffi::OsString;
use std::path::Path;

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
    /// UI.
    ///
    /// # Errors
    /// Returns a description when `url` is not a web address or the opener cannot be started.
    fn open_url(&self, url: &str) -> Result<(), String> {
        bcode_desktop_open::open_web_url(url).map_err(|error| error.to_string())
    }

    /// The program and arguments that open a file in this terminal, when the session has no
    /// desktop for [`Self::open_file`]. The UI is suspended while it runs.
    fn terminal_file_opener(&self, path: &Path) -> Option<Vec<OsString>> {
        bcode_desktop_open::terminal_file_opener(path)
    }

    /// Open a file with its default program, without suspending the UI.
    ///
    /// # Errors
    /// Returns a description when the file is missing or the opener cannot be started.
    fn open_file(&self, path: &Path) -> Result<(), String> {
        bcode_desktop_open::open_file(path).map_err(|error| error.to_string())
    }
}

/// Host with no extra capabilities.
#[derive(Debug, Clone, Copy, Default)]
pub struct StandaloneHost;

impl GitUiHost for StandaloneHost {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_web_addresses_open_as_urls() {
        for url in ["file:///x", r"\\host\x.exe", "x.exe"] {
            let error = StandaloneHost.open_url(url).expect_err(url);
            assert!(error.contains("not a web address"), "{error}");
        }
    }
}
