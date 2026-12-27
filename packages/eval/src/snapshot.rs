//! What a run changed in its workspace, as the judges read it.
//!
//! A workspace without a repository has nothing to compare with, so its files are listed with their
//! contents. A run can leave any amount of data behind; the listing is limited and says so.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read as _};
use std::path::Path;

use bcode_plugin_sdk::path::display_from_current_dir;

use super::{DiffStats, EvalError, diff_stats, remaining_execution_budget};

/// The part of one file that is listed.
const MAX_FILE_BYTES: usize = 64 * 1024;
/// The size of a whole listing, apart from the line that tells what is missing.
const MAX_LISTING_BYTES: usize = 1024 * 1024;

/// The changes inside a workspace.
#[derive(Debug, Default)]
pub struct WorkspaceDiff {
    pub text: String,
    pub stats: DiffStats,
    /// Whether a listing leaves out contents or entries, so what it does not show may still exist.
    pub incomplete: bool,
    /// The size of the file contents that a listing leaves out.
    omitted_bytes: u64,
}

impl WorkspaceDiff {
    /// The output of `git diff`.
    pub fn from_git(output: &[u8]) -> Self {
        let text = String::from_utf8_lossy(output).into_owned();
        Self {
            stats: diff_stats(&text),
            text,
            ..Self::default()
        }
    }

    /// The size of the changes, including contents that `text` leaves out.
    pub const fn bytes(&self) -> u64 {
        (self.text.len() as u64).saturating_add(self.omitted_bytes)
    }

    /// Check that `text` shows everything, before a verdict that depends on what it does not show.
    ///
    /// # Errors
    ///
    /// Returns an error when contents or entries were left out.
    pub fn require_complete(&self) -> Result<(), EvalError> {
        if self.incomplete {
            return Err(EvalError::Validation(
                "the listing of the workspace leaves out contents that decide this verdict; judge the files with a command"
                    .into(),
            ));
        }
        Ok(())
    }

    /// List the entries of `workspace`, sorted by name in each directory.
    ///
    /// # Errors
    ///
    /// Returns an error when the workspace itself cannot be read, or when the caller's execution
    /// budget ends during the walk. An entry in it that cannot be read is noted in the listing.
    pub fn list(workspace: &Path) -> Result<Self, EvalError> {
        fs::read_dir(workspace)?;
        let mut listing = Listing {
            root: workspace,
            diff: Self::default(),
            unlisted: 0,
        };
        listing.add_directory(workspace)?;
        let Listing {
            mut diff, unlisted, ..
        } = listing;
        if unlisted > 0 {
            diff.incomplete = true;
            diff.text.push_str(&format!(
                "[truncated: {unlisted} more entries are not listed]\n"
            ));
        }
        Ok(diff)
    }
}

/// A listing while it is made.
struct Listing<'a> {
    root: &'a Path,
    diff: WorkspaceDiff,
    /// The entries since the first one that did not fit.
    unlisted: usize,
}

impl Listing<'_> {
    fn add_directory(&mut self, directory: &Path) -> Result<(), EvalError> {
        let mut entries = Vec::new();
        match fs::read_dir(directory) {
            Ok(reader) => {
                for entry in reader {
                    require_time()?;
                    match entry {
                        Ok(entry) => entries.push(entry),
                        Err(error) => {
                            self.add_unreadable(directory, &error);
                            break;
                        }
                    }
                }
            }
            Err(error) => self.add_unreadable(directory, &error),
        }
        entries.sort_by_cached_key(fs::DirEntry::file_name);
        for entry in entries {
            require_time()?;
            let path = entry.path();
            if path.file_name() == Some(OsStr::new(".git")) {
                continue;
            }
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                Err(error) => {
                    self.add_unreadable(&path, &error);
                    continue;
                }
            };
            if kind.is_dir() {
                self.add_directory(&path)?;
                continue;
            }
            self.diff.stats.files_changed += 1;
            if kind.is_file() {
                let size = entry.metadata().map_or(0, |metadata| metadata.len());
                self.add_file(&path, size);
            } else if kind.is_symlink() {
                let target = fs::read_link(&path).unwrap_or_default();
                self.add(&path, &format!("[symbolic link to {}]\n", target.display()));
            } else {
                self.add(&path, "[not a regular file]\n");
            }
        }
        Ok(())
    }

    fn add_file(&mut self, path: &Path, size: u64) {
        // Nothing after the first entry that did not fit is listed, so do not read it.
        let (contents, shown) = if self.unlisted > 0 {
            (String::new(), 0)
        } else {
            read_start(path, size).unwrap_or_else(|error| {
                self.diff.incomplete = true;
                (unreadable(&error), 0)
            })
        };
        let shown = if self.add(path, &contents) { shown } else { 0 };
        if shown < size {
            self.diff.incomplete = true;
            self.diff.omitted_bytes = self.diff.omitted_bytes.saturating_add(size - shown);
        }
    }

    fn add_unreadable(&mut self, path: &Path, error: &io::Error) {
        self.diff.incomplete = true;
        self.add(path, &unreadable(error));
    }

    /// Add one entry, or count it as unlisted. Returns whether it is listed.
    fn add(&mut self, path: &Path, contents: &str) -> bool {
        let relative = path.strip_prefix(self.root).unwrap_or(path);
        let mut section = format!("--- {}\n{contents}", display_from_current_dir(relative));
        if !contents.ends_with('\n') {
            section.push('\n');
        }
        if self.unlisted > 0 || self.diff.text.len() + section.len() > MAX_LISTING_BYTES {
            self.unlisted += 1;
            return false;
        }
        self.diff.text.push_str(&section);
        true
    }
}

/// The text of a file of `size` bytes, up to the limit for one file, and how many bytes it shows.
fn read_start(path: &Path, size: u64) -> io::Result<(String, u64)> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.contains(&0) {
        return Ok((format!("[binary file of {size} bytes]\n"), 0));
    }
    if bytes.len() <= MAX_FILE_BYTES {
        let text = String::from_utf8_lossy(&bytes).into_owned();
        return Ok((text, bytes.len() as u64));
    }
    bytes.truncate(MAX_FILE_BYTES);
    // Do not show the first half of a character as damage.
    if let Err(error) = std::str::from_utf8(&bytes)
        && error.error_len().is_none()
    {
        bytes.truncate(error.valid_up_to());
    }
    let shown = bytes.len();
    let text = format!(
        "{}\n[truncated: {shown} of {size} bytes are listed]\n",
        String::from_utf8_lossy(&bytes)
    );
    Ok((text, shown as u64))
}

fn unreadable(error: &io::Error) -> String {
    format!("[cannot be read: {error}]\n")
}

fn require_time() -> Result<(), EvalError> {
    if remaining_execution_budget(true).is_some_and(|remaining| remaining.is_zero()) {
        return Err(EvalError::Validation(
            "the execution budget ended while the workspace was listed".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EvalExecutionBudget, with_execution_budget};
    use std::time::{Duration, Instant};

    fn workspace(files: &[(&str, &[u8])]) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        for (path, contents) in files {
            let path = root.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }
        root
    }

    #[test]
    fn files_are_sorted_counted_and_binary_ones_only_named() {
        let root = workspace(&[
            ("c.txt", b"- c\n"),
            ("b/two.txt", b"two"),
            ("b/one.bin", b"\x7fELF\0\0"),
            ("a.txt", b"+ a\n"),
            (".git/HEAD", b"not listed"),
        ]);
        let listing = WorkspaceDiff::list(root.path()).unwrap();
        assert_eq!(
            listing.text,
            "--- a.txt\n+ a\n--- b/one.bin\n[binary file of 6 bytes]\n--- b/two.txt\ntwo\n--- c.txt\n- c\n"
        );
        assert_eq!(listing.stats.files_changed, 4);
        // The contents of a file are no diff, whatever its lines begin with.
        assert_eq!((listing.stats.additions, listing.stats.deletions), (0, 0));
        // What a binary file holds is not shown, but its size counts.
        assert!(listing.incomplete);
        assert_eq!(listing.bytes(), listing.text.len() as u64 + 6);
        fs::remove_file(root.path().join("b/one.bin")).unwrap();
        let listing = WorkspaceDiff::list(root.path()).unwrap();
        assert!(!listing.incomplete);
        assert_eq!(listing.bytes(), listing.text.len() as u64);
    }

    #[cfg(unix)]
    #[test]
    fn links_are_named_and_counted_but_not_followed() {
        let root = workspace(&[("real/secret.txt", b"secret\n")]);
        let outside = workspace(&[("other.txt", b"other\n")]);
        std::os::unix::fs::symlink("real/secret.txt", root.path().join("file")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("tree")).unwrap();
        std::os::unix::fs::symlink("nowhere", root.path().join("zero")).unwrap();
        let listing = WorkspaceDiff::list(root.path()).unwrap();
        assert_eq!(
            listing.text,
            format!(
                "--- file\n[symbolic link to real/secret.txt]\n--- real/secret.txt\nsecret\n--- tree\n[symbolic link to {}]\n--- zero\n[symbolic link to nowhere]\n",
                outside.path().display()
            )
        );
        assert_eq!(listing.stats.files_changed, 4);
        assert!(!listing.incomplete);
    }

    #[test]
    fn a_long_file_is_cut_between_characters() {
        // The limit falls into the middle of a character.
        let contents = format!("x{}", "é".repeat(MAX_FILE_BYTES));
        let root = workspace(&[("long.txt", contents.as_bytes()), ("next.txt", b"next\n")]);
        let listing = WorkspaceDiff::list(root.path()).unwrap();
        assert!(listing.incomplete);
        assert!(!listing.text.contains('\u{fffd}'));
        let note = format!(
            "é\n[truncated: {} of {} bytes are listed]\n--- next.txt\nnext\n",
            MAX_FILE_BYTES - 1,
            contents.len()
        );
        assert!(listing.text.ends_with(&note));
    }

    #[test]
    fn a_large_workspace_is_cut_but_its_files_are_counted() {
        let contents = vec![b'x'; MAX_FILE_BYTES];
        let names = (0..20).map(|n| format!("{n:02}.txt")).collect::<Vec<_>>();
        let files = names
            .iter()
            .map(|name| (name.as_str(), contents.as_slice()))
            .collect::<Vec<_>>();
        let root = workspace(&files);
        let listing = WorkspaceDiff::list(root.path()).unwrap();
        assert!(listing.incomplete);
        assert_eq!(listing.stats.files_changed, 20);
        assert!(listing.bytes() > 20 * MAX_FILE_BYTES as u64);
        assert!(listing.text.len() < MAX_LISTING_BYTES + 100);
        // Fifteen files fit next to their names.
        assert!(
            listing
                .text
                .ends_with("[truncated: 5 more entries are not listed]\n")
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_entry_that_cannot_be_read_is_noted() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = workspace(&[("a.txt", b"a\n"), ("closed/x", b""), ("z.txt", b"z\n")]);
        for name in ["a.txt", "closed"] {
            let closed = fs::Permissions::from_mode(0o000);
            fs::set_permissions(root.path().join(name), closed).unwrap();
        }
        let readable = File::open(root.path().join("a.txt")).is_ok();
        let listing = WorkspaceDiff::list(root.path());
        let open = fs::Permissions::from_mode(0o700);
        fs::set_permissions(root.path().join("closed"), open).unwrap();
        if readable {
            return; // The superuser can read everything.
        }
        let listing = listing.unwrap();
        assert!(listing.incomplete);
        for name in ["a.txt", "closed"] {
            let note = format!("--- {name}\n[cannot be read: ");
            assert!(listing.text.contains(&note), "{}", listing.text);
        }
        assert!(listing.text.ends_with("--- z.txt\nz\n"));
        assert!(WorkspaceDiff::list(&root.path().join("missing")).is_err());
    }

    #[test]
    fn the_walk_ends_with_the_execution_budget() {
        let root = workspace(&[("a.txt", b"a\n")]);
        let now = Instant::now();
        let ended = EvalExecutionBudget {
            execution_deadline: now,
            deadline: now,
        };
        let error = with_execution_budget(ended, || WorkspaceDiff::list(root.path()));
        assert!(error.unwrap_err().to_string().contains("budget ended"));
        let ample = EvalExecutionBudget::new(Duration::from_secs(600)).unwrap();
        let listing = with_execution_budget(ample, || WorkspaceDiff::list(root.path())).unwrap();
        assert_eq!(listing.text, "--- a.txt\na\n");
    }
}
