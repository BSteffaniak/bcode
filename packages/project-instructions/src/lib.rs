#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Deterministic discovery of repository project instructions, and loading of the user-scoped
//! instructions file.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::fs;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

/// Project-instruction discovery contract version.
pub const PROJECT_INSTRUCTION_SET_VERSION: u32 = 1;
/// Default maximum bytes accepted from one instruction file.
pub const DEFAULT_MAX_INSTRUCTION_BYTES: u64 = 256 * 1024;

/// One applicable instruction file in root-to-target precedence order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectInstructionFile {
    /// Normalized repository-relative path.
    pub path: String,
    /// SHA-256 of the complete UTF-8 content.
    pub sha256: String,
    /// Complete bounded UTF-8 content.
    pub content: String,
}

/// Applicable project instructions and their canonical aggregate fingerprint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectInstructionSet {
    /// Contract version.
    pub version: u32,
    /// Files in root-to-target precedence order.
    pub files: Vec<ProjectInstructionFile>,
    /// SHA-256 over ordered normalized paths and file digests.
    pub fingerprint_sha256: String,
}

impl ProjectInstructionSet {
    /// Render instruction content in precedence order for agent context.
    #[must_use]
    pub fn content(&self) -> String {
        self.files
            .iter()
            .map(|file| file.content.as_str())
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

/// The outcome of [`discover_project_instructions`].
#[derive(Debug)]
pub struct ProjectInstructionDiscovery {
    /// The applicable files that could be used.
    pub instructions: ProjectInstructionSet,
    /// The applicable files that were left out, in the same order.
    pub skipped: Vec<SkippedInstructionFile>,
}

/// An applicable instruction file that was left out.
#[derive(Debug)]
pub struct SkippedInstructionFile {
    /// Normalized repository-relative path.
    pub path: String,
    /// Why the file cannot be used.
    pub error: ProjectInstructionError,
}

/// Project-instruction discovery failure.
#[derive(Debug, thiserror::Error)]
pub enum ProjectInstructionError {
    /// An absolute target path does not start with the canonical repository root, the repository
    /// root is not a directory, or an instruction file behind a linked directory lies elsewhere.
    #[error("project instruction path is outside the canonical repository root")]
    OutsideRepository,
    /// A target path contains a `..`, root, or prefix component after the repository root is
    /// stripped, or an instruction file is not a regular file.
    #[error("project instruction path is ambiguous or contains traversal")]
    AmbiguousPath,
    /// A repository instruction file is itself a symlink, wherever it points.
    #[error("project instruction file escapes through a symlink: {0}")]
    SymlinkEscape(String),
    #[error("project instruction file exceeds {limit} bytes: {path}")]
    Oversized { path: String, limit: u64 },
    #[error("project instruction file is not valid UTF-8: {0}")]
    InvalidEncoding(String),
    #[error("project instruction I/O failed for {path}: {source}")]
    Io {
        /// The repository root as given if it cannot be canonicalized; otherwise the instruction
        /// file, relative to the repository root or configuration directory.
        path: String,
        #[source]
        source: std::io::Error,
    },
}

/// Discover applicable `AGENTS.md` files for one or more repository-relative target paths.
///
/// Absolute target paths are also accepted if they start with the canonical repository root. An
/// empty `target_paths` yields no files, not even the root `AGENTS.md`.
///
/// Files are returned in root-to-leaf precedence order. Duplicate files applicable to multiple
/// targets are emitted once. Each file's size is checked against `max_file_bytes` before it is
/// read, but the read itself is not bounded, so a file that grows in between can exceed the limit.
///
/// Do not start a relative target with a `.` component, as in `./src`: the root `AGENTS.md` is then
/// returned twice, as can be other files that another target reaches without the `.`.
///
/// A file that cannot be used is left out and reported in
/// [`ProjectInstructionDiscovery::skipped`]; the others still apply. That is an `AGENTS.md` that
/// is itself a symlink, lies outside the repository root behind a symlinked directory, is not a
/// regular file, exceeds `max_file_bytes`, is not valid UTF-8 or cannot be read.
///
/// # Errors
///
/// * [`ProjectInstructionError::OutsideRepository`] when `repository_root` is not a directory,
///   or an absolute target path does not start with the canonical root.
/// * [`ProjectInstructionError::AmbiguousPath`] when a target path contains traversal.
/// * [`ProjectInstructionError::Io`] when the root cannot be canonicalized.
pub fn discover_project_instructions(
    repository_root: &Path,
    target_paths: &[PathBuf],
    max_file_bytes: u64,
) -> Result<ProjectInstructionDiscovery, ProjectInstructionError> {
    let root = repository_root
        .canonicalize()
        .map_err(|source| ProjectInstructionError::Io {
            path: repository_root.display().to_string(),
            source,
        })?;
    if !root.is_dir() {
        return Err(ProjectInstructionError::OutsideRepository);
    }
    let mut relative_candidates = std::collections::BTreeSet::new();
    for target in target_paths {
        let relative = normalize_target(&root, target)?;
        let mut directory = PathBuf::new();
        relative_candidates.insert(PathBuf::from("AGENTS.md"));
        let components = relative.components().collect::<Vec<_>>();
        let directory_count = if root.join(&relative).is_dir() {
            components.len()
        } else {
            components.len().saturating_sub(1)
        };
        for component in components.into_iter().take(directory_count) {
            directory.push(component.as_os_str());
            relative_candidates.insert(directory.join("AGENTS.md"));
        }
    }
    let mut candidates = relative_candidates.into_iter().collect::<Vec<_>>();
    candidates.sort_by(|left, right| {
        left.components()
            .count()
            .cmp(&right.components().count())
            .then_with(|| left.cmp(right))
    });
    let mut files = Vec::new();
    let mut skipped = Vec::new();
    for relative in candidates {
        match read_instruction_file(&root, &relative, max_file_bytes) {
            Ok(file) => files.extend(file),
            Err(error) => skipped.push(SkippedInstructionFile {
                path: normalize_relative_display(&relative),
                error,
            }),
        }
    }
    let mut fingerprint = Sha256::new();
    for file in &files {
        fingerprint.update(file.path.as_bytes());
        fingerprint.update([0]);
        fingerprint.update(file.sha256.as_bytes());
        fingerprint.update([0]);
    }
    Ok(ProjectInstructionDiscovery {
        instructions: ProjectInstructionSet {
            version: PROJECT_INSTRUCTION_SET_VERSION,
            files,
            fingerprint_sha256: digest_hex(fingerprint.finalize()),
        },
        skipped,
    })
}

/// Read one instruction file of `root`, or `None` when it does not exist.
fn read_instruction_file(
    root: &Path,
    relative: &Path,
    max_file_bytes: u64,
) -> Result<Option<ProjectInstructionFile>, ProjectInstructionError> {
    let candidate = root.join(relative);
    let path = || relative.display().to_string();
    let io_error = |source| ProjectInstructionError::Io {
        path: path(),
        source,
    };
    let metadata = match fs::symlink_metadata(&candidate) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(io_error(source)),
    };
    if metadata.file_type().is_symlink() {
        return Err(ProjectInstructionError::SymlinkEscape(path()));
    }
    if !metadata.is_file() {
        return Err(ProjectInstructionError::AmbiguousPath);
    }
    let real = candidate.canonicalize().map_err(io_error)?;
    if !real.starts_with(root) {
        return Err(ProjectInstructionError::OutsideRepository);
    }
    if metadata.len() > max_file_bytes {
        return Err(ProjectInstructionError::Oversized {
            path: path(),
            limit: max_file_bytes,
        });
    }
    let bytes = fs::read(&real).map_err(io_error)?;
    let sha256 = sha256_hex(&bytes);
    let content =
        String::from_utf8(bytes).map_err(|_| ProjectInstructionError::InvalidEncoding(path()))?;
    Ok(Some(ProjectInstructionFile {
        path: normalize_relative_display(relative),
        sha256,
        content,
    }))
}

/// File name of the user-scoped instructions file inside the Bcode configuration directory.
///
/// It shares the repository `AGENTS.md` name and format so the same content conventions apply
/// to both scopes.
pub const USER_INSTRUCTIONS_FILE_NAME: &str = "AGENTS.md";

/// The user-scoped instructions file: environment facts and preferences that apply across
/// every repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserInstructionFile {
    /// SHA-256 of the complete UTF-8 content.
    pub sha256: String,
    /// Complete bounded UTF-8 content.
    pub content: String,
}

/// Load the user-scoped instructions file from `config_dir`.
///
/// Returns `Ok(None)` when the directory or the file does not exist, or when the file holds only
/// whitespace, including a dangling symlink. The file is owned by the user, so it may be a symlink
/// to any location (for example into a Nix store managed by home-manager); the final target must
/// still be a regular file. Reads are bounded by `max_file_bytes`.
///
/// # Errors
///
/// * [`ProjectInstructionError::AmbiguousPath`] when the final target is not a regular file,
///   such as a directory or FIFO.
/// * [`ProjectInstructionError::Oversized`] when the file exceeds `max_file_bytes`.
/// * [`ProjectInstructionError::InvalidEncoding`] when the content is not valid UTF-8.
/// * [`ProjectInstructionError::Io`] for any other I/O failure.
pub fn load_user_instructions(
    config_dir: &Path,
    max_file_bytes: u64,
) -> Result<Option<UserInstructionFile>, ProjectInstructionError> {
    let io_error = |source| ProjectInstructionError::Io {
        path: USER_INSTRUCTIONS_FILE_NAME.to_owned(),
        source,
    };
    let root = match config_dir.canonicalize() {
        Ok(root) => root,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(io_error(source)),
    };
    let candidate = root.join(USER_INSTRUCTIONS_FILE_NAME);
    let metadata = match fs::symlink_metadata(&candidate) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(io_error(source)),
    };
    let resolved = if metadata.file_type().is_symlink() {
        match candidate.canonicalize() {
            Ok(resolved) => resolved,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(io_error(source)),
        }
    } else {
        candidate
    };
    // Check the type before opening so a FIFO or device never blocks or streams.
    if !fs::metadata(&resolved).map_err(io_error)?.is_file() {
        return Err(ProjectInstructionError::AmbiguousPath);
    }
    let file = fs::File::open(&resolved).map_err(io_error)?;
    let metadata = file.metadata().map_err(io_error)?;
    if !metadata.is_file() {
        return Err(ProjectInstructionError::AmbiguousPath);
    }
    let oversized = || ProjectInstructionError::Oversized {
        path: USER_INSTRUCTIONS_FILE_NAME.to_owned(),
        limit: max_file_bytes,
    };
    if metadata.len() > max_file_bytes {
        return Err(oversized());
    }
    // The file may grow between the size check and the read; never read past the bound.
    let mut bytes = Vec::new();
    file.take(max_file_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    if bytes.len() as u64 > max_file_bytes {
        return Err(oversized());
    }
    let content = String::from_utf8(bytes).map_err(|_| {
        ProjectInstructionError::InvalidEncoding(USER_INSTRUCTIONS_FILE_NAME.to_owned())
    })?;
    if content.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(UserInstructionFile {
        sha256: sha256_hex(content.as_bytes()),
        content,
    }))
}

fn normalize_target(root: &Path, target: &Path) -> Result<PathBuf, ProjectInstructionError> {
    let relative = if target.is_absolute() {
        target
            .strip_prefix(root)
            .map_err(|_| ProjectInstructionError::OutsideRepository)?
            .to_path_buf()
    } else {
        target.to_path_buf()
    };
    if relative.components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return Err(ProjectInstructionError::AmbiguousPath);
    }
    Ok(relative)
}

fn normalize_relative_display(path: &Path) -> String {
    path.components()
        .filter_map(|component| match component {
            Component::Normal(value) => Some(value.to_string_lossy()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn sha256_hex(bytes: &[u8]) -> String {
    digest_hex(Sha256::digest(bytes))
}

fn digest_hex(digest: impl AsRef<[u8]>) -> String {
    digest
        .as_ref()
        .iter()
        .fold(String::with_capacity(64), |mut output, byte| {
            write!(&mut output, "{byte:02x}").expect("writing to a string cannot fail");
            output
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_root_to_target_union_with_stable_fingerprint() {
        let temp = tempfile::tempdir().expect("temp");
        fs::create_dir_all(temp.path().join("src/nested")).expect("directories");
        fs::write(temp.path().join("AGENTS.md"), "root").expect("root");
        fs::write(temp.path().join("src/AGENTS.md"), "source").expect("source");
        let set = discover_project_instructions(
            temp.path(),
            &[PathBuf::from("src/nested/file.rs")],
            DEFAULT_MAX_INSTRUCTION_BYTES,
        )
        .expect("instructions")
        .instructions;
        assert_eq!(
            set.files
                .iter()
                .map(|file| file.path.as_str())
                .collect::<Vec<_>>(),
            ["AGENTS.md", "src/AGENTS.md"]
        );
        assert_eq!(set.content(), "root\n\nsource");
        assert_eq!(set.fingerprint_sha256.len(), 64);
        assert_eq!(
            set,
            discover_project_instructions(
                temp.path(),
                &[PathBuf::from("src/nested/file.rs")],
                DEFAULT_MAX_INSTRUCTION_BYTES,
            )
            .expect("stable")
            .instructions
        );
    }

    #[test]
    fn a_target_outside_the_repository_is_an_error() {
        let temp = tempfile::tempdir().expect("temp");
        assert!(matches!(
            discover_project_instructions(temp.path(), &[PathBuf::from("../escape")], 10),
            Err(ProjectInstructionError::AmbiguousPath)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_used_is_left_out_alone() {
        let temp = tempfile::tempdir().expect("temp");
        let outside = tempfile::NamedTempFile::new().expect("outside");
        let nested = temp.path().join("a/b/c/d/e");
        fs::create_dir_all(nested.join("AGENTS.md")).expect("directories");
        fs::write(temp.path().join("AGENTS.md"), "root").expect("root");
        fs::write(temp.path().join("a/AGENTS.md"), "far too long").expect("oversized");
        fs::write(temp.path().join("a/b/AGENTS.md"), [0xff]).expect("invalid");
        std::os::unix::fs::symlink(outside.path(), temp.path().join("a/b/c/AGENTS.md"))
            .expect("symlink");
        fs::write(temp.path().join("a/b/c/d/AGENTS.md"), "leaf").expect("leaf");

        let found = discover_project_instructions(temp.path(), &[PathBuf::from("a/b/c/d/e")], 10)
            .expect("discovery");

        assert_eq!(found.instructions.content(), "root\n\nleaf");
        let skipped = found
            .skipped
            .iter()
            .map(|file| (file.path.as_str(), &file.error))
            .collect::<Vec<_>>();
        assert!(
            matches!(
                skipped[..],
                [
                    (
                        "a/AGENTS.md",
                        ProjectInstructionError::Oversized { limit: 10, .. }
                    ),
                    ("a/b/AGENTS.md", ProjectInstructionError::InvalidEncoding(_)),
                    ("a/b/c/AGENTS.md", ProjectInstructionError::SymlinkEscape(_)),
                    (
                        "a/b/c/d/e/AGENTS.md",
                        ProjectInstructionError::AmbiguousPath
                    ),
                ]
            ),
            "{skipped:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn follows_linked_directories_only_within_the_repository() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().expect("temp");
        let outside = tempfile::tempdir().expect("outside");
        fs::write(temp.path().join("AGENTS.md"), "root").expect("root file");
        fs::write(outside.path().join("AGENTS.md"), "outside").expect("outside file");
        fs::create_dir(temp.path().join("real")).expect("directory");
        fs::write(temp.path().join("real/AGENTS.md"), "inside").expect("inside file");
        symlink("real", temp.path().join("within")).expect("symlink");
        symlink(outside.path(), temp.path().join("away")).expect("symlink");
        let discover = |target: &str| {
            discover_project_instructions(temp.path(), &[target.into()], 100).expect("discovery")
        };
        let within = discover("within/file");
        assert_eq!(within.instructions.content(), "root\n\ninside");
        assert!(within.skipped.is_empty());
        let away = discover("away/file");
        assert_eq!(away.instructions.content(), "root");
        assert!(matches!(
            &away.skipped[..],
            [SkippedInstructionFile {
                path,
                error: ProjectInstructionError::OutsideRepository
            }] if path == "away/AGENTS.md"
        ));
        fs::remove_file(outside.path().join("AGENTS.md")).expect("remove");
        assert!(discover("away/file").skipped.is_empty());
    }

    #[test]
    fn user_instructions_load_when_present_and_are_absent_otherwise() {
        let temp = tempfile::tempdir().expect("temp");
        assert_eq!(
            load_user_instructions(&temp.path().join("missing"), 64).expect("missing dir"),
            None
        );
        assert_eq!(
            load_user_instructions(temp.path(), 64).expect("missing file"),
            None
        );
        fs::write(temp.path().join(USER_INSTRUCTIONS_FILE_NAME), " \n").expect("blank");
        assert_eq!(
            load_user_instructions(temp.path(), 64).expect("blank"),
            None
        );
        fs::write(temp.path().join(USER_INSTRUCTIONS_FILE_NAME), "hooks amend").expect("file");
        let loaded = load_user_instructions(temp.path(), 64)
            .expect("present")
            .expect("content");
        assert_eq!(loaded.content, "hooks amend");
        assert_eq!(loaded.sha256.len(), 64);
    }

    #[test]
    fn user_instructions_fail_closed_for_oversize_encoding_and_directories() {
        let temp = tempfile::tempdir().expect("temp");
        let file = temp.path().join(USER_INSTRUCTIONS_FILE_NAME);
        fs::write(&file, "too long").expect("oversized");
        assert!(matches!(
            load_user_instructions(temp.path(), 4),
            Err(ProjectInstructionError::Oversized { limit: 4, .. })
        ));
        fs::write(&file, [0xff]).expect("invalid");
        assert!(matches!(
            load_user_instructions(temp.path(), 4),
            Err(ProjectInstructionError::InvalidEncoding(_))
        ));
        fs::remove_file(&file).expect("remove");
        fs::create_dir(&file).expect("directory");
        assert!(matches!(
            load_user_instructions(temp.path(), 4),
            Err(ProjectInstructionError::AmbiguousPath)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn user_instruction_symlinks_may_point_anywhere_but_must_reach_a_regular_file() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().expect("temp");
        // Simulates a home-manager link into the Nix store, outside the config directory.
        let store = tempfile::tempdir().expect("store");
        let target = store.path().join("hm_AGENTS.md");
        fs::write(&target, "managed").expect("store content");
        let link = temp.path().join(USER_INSTRUCTIONS_FILE_NAME);
        symlink(&target, &link).expect("symlink");
        assert_eq!(
            load_user_instructions(temp.path(), 64)
                .expect("outside target")
                .map(|file| file.content),
            Some("managed".to_owned())
        );
        fs::remove_file(&link).expect("remove");
        symlink(store.path(), &link).expect("directory symlink");
        assert!(matches!(
            load_user_instructions(temp.path(), 64),
            Err(ProjectInstructionError::AmbiguousPath)
        ));
        fs::remove_file(&link).expect("remove");
        let fifo = store.path().join("fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo");
        assert!(status.success());
        symlink(&fifo, &link).expect("fifo symlink");
        assert!(matches!(
            load_user_instructions(temp.path(), 64),
            Err(ProjectInstructionError::AmbiguousPath)
        ));
        fs::remove_file(&link).expect("remove");
        symlink(store.path().join("missing"), &link).expect("dangling symlink");
        assert_eq!(
            load_user_instructions(temp.path(), 64).expect("dangling"),
            None
        );
    }
}
