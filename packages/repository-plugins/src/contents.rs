//! The files below a plugin directory, by what is in them.

use std::collections::BTreeMap;
use std::io::{self, Read as _};
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// Most files and directories. An installed plugin has fewer than ten.
const MAX_ENTRIES: usize = 4096;
/// Most bytes. A plugin with debugging information has some hundred megabytes.
const MAX_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// Deepest directory; the layout of installed plugins has three levels.
const MAX_DEPTH: usize = 8;

/// The SHA-256 of each file, by its path below the directory with `/` between the names.
///
/// Links count as what they lead to. Hidden entries are left out, here as in a copy: no plugin is
/// discovered in them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Contents(BTreeMap<String, String>);

impl Contents {
    /// Read every file below `directory`.
    ///
    /// # Errors
    ///
    /// * A file or directory cannot be read, or has a name that is not Unicode.
    /// * There are more files, bytes or levels than installed plugins have.
    pub fn of(directory: &Path) -> io::Result<Self> {
        let mut files = BTreeMap::new();
        visit(directory, |name, path| {
            files.insert(name.to_owned(), sha256_of(path)?);
            Ok(())
        })?;
        Ok(Self(files))
    }

    /// Whether there is no file.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Identifies these files with these contents.
    #[must_use]
    pub fn digest(&self) -> String {
        let mut hash = Sha256::new();
        for (name, digest) in &self.0 {
            // A name has no NUL, and a digest a fixed length.
            hash.update(name.as_bytes());
            hash.update([0]);
            hash.update(digest.as_bytes());
        }
        hex::encode(hash.finalize())
    }
}

/// Copy every file below `from` to the same place below `to`, for the user alone.
pub fn copy(from: &Path, to: &Path) -> io::Result<()> {
    visit(from, |name, path| {
        let target = to.join(name);
        if let Some(parent) = target.parent() {
            bcode_confined_fs::create_private_dir_all(parent)?;
        }
        std::fs::copy(path, &target)?;
        private(&target)
    })
}

#[cfg(unix)]
fn private(file: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600))
}

/// A new file has the access control of its directory, which is private.
#[cfg(not(unix))]
#[allow(clippy::unnecessary_wraps)] // As on Unix.
const fn private(_: &Path) -> io::Result<()> {
    Ok(())
}

fn sha256_of(path: &Path) -> io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 256 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            return Ok(hex::encode(hash.finalize()));
        }
        hash.update(&buffer[..read]);
    }
}

struct Budget {
    entries: usize,
    bytes: u64,
}

fn visit(directory: &Path, mut file: impl FnMut(&str, &Path) -> io::Result<()>) -> io::Result<()> {
    let mut budget = Budget {
        entries: MAX_ENTRIES,
        bytes: MAX_BYTES,
    };
    visit_below(directory, "", 0, &mut budget, &mut file)
}

fn visit_below(
    directory: &Path,
    prefix: &str,
    depth: usize,
    budget: &mut Budget,
    file: &mut impl FnMut(&str, &Path) -> io::Result<()>,
) -> io::Result<()> {
    let refused = |reason: &str| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {reason}", directory.display()),
        )
    };
    if depth > MAX_DEPTH {
        return Err(refused("too many levels of directories for plugins"));
    }
    for entry in std::fs::read_dir(directory)? {
        budget.entries = budget
            .entries
            .checked_sub(1)
            .ok_or_else(|| refused("too many files for plugins"))?;
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| refused("a name in it is not Unicode"))?;
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let metadata = match std::fs::metadata(&path) {
            Ok(metadata) => metadata,
            // A link that leads nowhere holds nothing. Once it does, it is a new file here.
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let name = format!("{prefix}{name}");
        if metadata.is_dir() {
            visit_below(&path, &format!("{name}/"), depth + 1, budget, file)?;
        } else if metadata.is_file() {
            budget.bytes = budget
                .bytes
                .checked_sub(metadata.len())
                .ok_or_else(|| refused("too many bytes for plugins"))?;
            file(&name, &path)?;
        }
        // Pipes, sockets and devices are no part of a plugin, and reading one may never end.
    }
    Ok(())
}
